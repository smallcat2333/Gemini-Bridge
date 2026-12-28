use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

fn pick_free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().unwrap().port()
}

struct ServerGuard {
    child: Child,
    port: u16,
    cleanup_paths: Vec<std::path::PathBuf>,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for p in &self.cleanup_paths {
            if p.is_dir() {
                let _ = std::fs::remove_dir_all(p);
            } else {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

#[derive(Clone, Debug)]
enum MockTurnMode {
    Instant { text: String, thought: String },
    SlowStream { partial_text: String, thought: String },
    HangBeforeFirstToken,
    /// Two-step stream: step 1 emits `step1_text`/`step1_thought` while generating, step 2 settles with `step2_text`/`step2_thought`.
    TwoStepStream {
        step1_text: String,
        step1_thought: String,
        step2_text: String,
        step2_thought: String,
    },
    /// Shows a pending permission card while waiting for approval.
    PendingPermissionCard,
}

#[derive(Default)]
struct MockCdpState {
    mode: Option<MockTurnMode>,
    captured_prompts: Vec<String>,
    captured_submissions: Vec<(String, String)>,
    current_page_url: String,
    uploaded_files: Vec<String>,
    uploaded_file_existed_at_upload: Vec<bool>,
    slow_file_preview_delay_ms: u64,
    poll_include_thoughts: Vec<bool>,
    stop_eval_count: usize,
    stop_clicked_count: usize,
    stop_appear_after_attempts: usize,
    stop_active_clicked: bool,
    slow_submit_delay_ms: u64,
    navigated_urls: Vec<String>,
    closed_targets: usize,
    poll_count: usize,
    current_response_count: usize,
    composer_has_text: bool,
    submitted_user_turns: usize,
}

impl MockCdpState {
    fn set_mode(&mut self, mode: MockTurnMode) {
        self.mode = Some(mode);
        self.poll_count = 0;
        self.stop_active_clicked = false;
    }
}

async fn spawn_mock_cdp(state: Arc<Mutex<MockCdpState>>) -> (u16, tokio::task::JoinHandle<()>) {
    let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock cdp ws");
    let ws_port = ws_listener.local_addr().unwrap().port();
    let ws_state = state.clone();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = ws_listener.accept().await else {
                break;
            };
            let st = ws_state.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(msg)) = ws.next().await {
                    if let WsMessage::Text(txt) = msg {
                        let Ok(req) = serde_json::from_str::<Value>(&txt) else {
                            continue;
                        };
                        let id = req.get("id").cloned().unwrap_or(json!(0));
                        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                        let expr = req
                            .pointer("/params/expression")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");

                        let result = match method {
                            "Target.getTargets" => json!({
                                "targetInfos": [{
                                    "targetId": "page-mock-1",
                                    "type": "page",
                                    "title": "Gemini",
                                    "url": "https://gemini.google.com/app",
                                    "attached": false
                                }]
                            }),
                            "Target.createTarget" => json!({ "targetId": "page-mock-1" }),
                            "Target.attachToTarget" => json!({ "sessionId": "session-mock-1" }),
                            "Target.closeTarget" => {
                                st.lock().unwrap().closed_targets += 1;
                                json!({ "success": true })
                            }
                            "Page.navigate" => {
                                if let Some(u) = req.pointer("/params/url").and_then(|v| v.as_str()) {
                                    let mut g = st.lock().unwrap();
                                    g.navigated_urls.push(u.to_string());
                                    g.current_page_url = u.to_string();
                                    g.current_response_count = 0;
                                    g.composer_has_text = false;
                                    g.submitted_user_turns = 0;
                                }
                                json!({ "frameId": "frame-1" })
                            }
                            "DOM.getDocument" => json!({ "root": { "nodeId": 1 } }),
                            "DOM.querySelector" => json!({ "nodeId": 42 }),
                            "DOM.setFileInputFiles" => {
                                if let Some(files) =
                                    req.pointer("/params/files").and_then(|v| v.as_array())
                                {
                                    let mut g = st.lock().unwrap();
                                    for f in files {
                                        if let Some(s) = f.as_str() {
                                            let existed = std::path::Path::new(s).exists();
                                            g.uploaded_files.push(s.to_string());
                                            g.uploaded_file_existed_at_upload.push(existed);
                                        }
                                    }
                                }
                                json!({})
                            }
                            "Input.insertText" => {
                                let delay_ms = {
                                    let mut g = st.lock().unwrap();
                                    if let Some(t) = req.pointer("/params/text").and_then(|v| v.as_str()) {
                                        let page_url = g.current_page_url.clone();
                                        g.captured_prompts.push(t.to_string());
                                        g.captured_submissions.push((page_url, t.to_string()));
                                        g.composer_has_text = !t.trim().is_empty();
                                        g.poll_count = 0;
                                    }
                                    g.slow_submit_delay_ms
                                };
                                if delay_ms > 0 {
                                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                                }
                                json!({})
                            }
                            "Runtime.evaluate" => {
                                if expr.contains("file-preview") {
                                    let delay_ms = st.lock().unwrap().slow_file_preview_delay_ms;
                                    if delay_ms > 0 {
                                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                                    }
                                }
                                let val = handle_mock_eval(expr, &st);
                                json!({ "result": { "type": "object", "value": val } })
                            }
                            _ => json!({}),
                        };

                        let reply = json!({ "id": id, "result": result });
                        if ws.send(WsMessage::Text(reply.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                }
            });
        }
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock cdp http");
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let body = if path.starts_with("/json/version") {
                    json!({
                        "Browser": "HeadlessChrome/132.0.0.0",
                        "Protocol-Version": "1.3",
                        "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 HeadlessChrome/132.0.0.0 Safari/537.36",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{}/devtools/browser/mock", ws_port)
                    })
                    .to_string()
                } else if path.starts_with("/json/new") {
                    json!({
                        "id": "page-mock-1",
                        "type": "page",
                        "title": "Gemini",
                        "url": "https://gemini.google.com/app",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{}/devtools/page/page-mock-1", ws_port)
                    })
                    .to_string()
                } else {
                    json!([{
                        "id": "page-mock-1",
                        "type": "page",
                        "title": "Gemini",
                        "url": "https://gemini.google.com/app",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{}/devtools/page/page-mock-1", ws_port)
                    }])
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (port, handle)
}

fn handle_mock_eval(expr: &str, state: &Arc<Mutex<MockCdpState>>) -> Value {
    if expr.contains("loginRequired") {
        return json!({ "ready": true, "captcha": false, "loginRequired": false, "reason": "" });
    }
    if expr.contains("editorPresent") && expr.contains("userQueryCount") {
        let g = state.lock().unwrap();
        return json!({
            "editorPresent": true,
            "editorEmpty": !g.composer_has_text,
            "hasText": g.composer_has_text,
            "pendingAttachmentChips": 0,
            "stopVisible": false,
            "thinkingOrBusy": false,
            "userQueryCount": g.submitted_user_turns,
            "latestUserQueryText": "",
            "modelResponseCount": g.current_response_count,
            "sendButtonAvailable": g.composer_has_text,
            "sendX": 120.0,
            "sendY": 120.0,
            "sendW": 32.0,
            "sendH": 32.0
        });
    }
    if expr.contains("findSendButton(editor)") && expr.contains("editorEmpty: false") {
        let mut g = state.lock().unwrap();
        if !g.composer_has_text {
            return json!({ "clicked": false, "stopVisible": false, "editorEmpty": true });
        }
        g.composer_has_text = false;
        g.submitted_user_turns += 1;
        return json!({
            "clicked": true,
            "stopVisible": false,
            "editorEmpty": false,
            "x": 120.0,
            "y": 120.0,
            "w": 32.0,
            "h": 32.0
        });
    }
    if expr.contains("nodes.length") && expr.contains("model-response") && !expr.contains("const lastThoughtLen") {
        let g = state.lock().unwrap();
        return json!(g.current_response_count);
    }
    if expr.contains("const lastThoughtLen") {
        let inc = expr.contains("const includeThoughts = true");
        let mut g = state.lock().unwrap();
        g.poll_include_thoughts.push(inc);
        g.poll_count += 1;
        let poll_n = g.poll_count;
        let next_count = g.current_response_count + 1;
        match g.mode.clone() {
            Some(MockTurnMode::Instant { text, thought }) => {
                if poll_n == 1 {
                    let thought_out = if inc { thought.clone() } else { String::new() };
                    json!({
                        "generating": true,
                        "waitingInput": false,
                        "pendingCard": null,
                        "count": next_count,
                        "hasNew": true,
                        "inPlace": false,
                        "text": text,
                        "thoughtText": thought_out,
                        "thoughtLen": thought.len(),
                        "statusSig": "streaming",
                        "alertText": "",
                        "settled": false
                    })
                } else {
                    g.current_response_count = next_count;
                    let thought_out = if inc { thought.clone() } else { String::new() };
                    json!({
                        "generating": false,
                        "waitingInput": false,
                        "pendingCard": null,
                        "count": next_count,
                        "hasNew": true,
                        "inPlace": false,
                        "text": text,
                        "thoughtText": thought_out,
                        "thoughtLen": thought.len(),
                        "statusSig": "done",
                        "alertText": "",
                        "settled": true
                    })
                }
            }
            Some(MockTurnMode::SlowStream { partial_text, thought }) => {
                let chunk = format!("{}{}", partial_text, ".".repeat(poll_n.min(5)));
                let thought_out = if inc { thought.clone() } else { String::new() };
                json!({
                    "generating": true,
                    "waitingInput": false,
                    "pendingCard": null,
                    "count": next_count,
                    "hasNew": true,
                    "inPlace": false,
                    "text": chunk,
                    "thoughtText": thought_out,
                    "thoughtLen": thought.len(),
                    "statusSig": "streaming",
                    "alertText": "",
                    "settled": false
                })
            }
            Some(MockTurnMode::TwoStepStream {
                step1_text,
                step1_thought,
                step2_text,
                step2_thought,
            }) => {
                if poll_n == 1 {
                    json!({
                        "generating": true,
                        "waitingInput": false,
                        "pendingCard": null,
                        "count": next_count,
                        "hasNew": true,
                        "inPlace": false,
                        "text": step1_text,
                        "thoughtText": if inc { step1_thought.clone() } else { String::new() },
                        "thoughtLen": step1_thought.len(),
                        "statusSig": "generating",
                        "alertText": "",
                        "settled": false
                    })
                } else {
                    g.current_response_count = next_count;
                    json!({
                        "generating": false,
                        "waitingInput": false,
                        "pendingCard": null,
                        "count": next_count,
                        "hasNew": true,
                        "inPlace": false,
                        "text": step2_text,
                        "thoughtText": if inc { step2_thought.clone() } else { String::new() },
                        "thoughtLen": step2_thought.len(),
                        "statusSig": "",
                        "alertText": "",
                        "settled": true
                    })
                }
            }
            Some(MockTurnMode::PendingPermissionCard) => {
                json!({
                    "generating": true,
                    "waitingInput": true,
                    "pendingCard": {
                        "title": "命令执行",
                        "summary": "Run mock command",
                        "hasAllow": true,
                        "hasDeny": true,
                        "allowLabel": "允许",
                        "denyLabel": "跳过",
                        "allowX": 100.0,
                        "allowY": 100.0,
                        "allowW": 60.0,
                        "allowH": 30.0,
                        "denyX": 180.0,
                        "denyY": 100.0,
                        "denyW": 60.0,
                        "denyH": 30.0
                    },
                    "count": next_count,
                    "hasNew": true,
                    "inPlace": false,
                    "text": "",
                    "thoughtText": "",
                    "thoughtLen": 0,
                    "statusSig": "waiting",
                    "alertText": "",
                    "settled": false
                })
            }
            Some(MockTurnMode::HangBeforeFirstToken) | None => {
                json!({
                    "generating": true,
                    "waitingInput": false,
                    "pendingCard": null,
                    "count": g.current_response_count,
                    "hasNew": false,
                    "inPlace": false,
                    "text": "",
                    "thoughtText": "",
                    "thoughtLen": 0,
                    "statusSig": "thinking",
                    "alertText": "",
                    "settled": false
                })
            }
        }
    } else if expr.contains("停止") || expr.to_ascii_lowercase().contains("stop") {
        let mut g = state.lock().unwrap();
        g.stop_eval_count += 1;
        if expr.contains("clicked: true") {
            if g.stop_appear_after_attempts > 0 {
                g.stop_appear_after_attempts -= 1;
                json!({ "clicked": false })
            } else {
                g.stop_clicked_count += 1;
                g.stop_active_clicked = true;
                json!({ "clicked": true, "x": 100.0, "y": 100.0, "w": 24.0, "h": 24.0 })
            }
        } else {
            // Probe script checking whether Stop button is still visible: false once clicked.
            json!(!g.stop_active_clicked)
        }
    } else if expr.contains("previewSel") && expr.contains("loadingSel") {
        let g = state.lock().unwrap();
        let count = g.uploaded_files.len().max(1);
        json!({ "ready": true, "count": count, "loading": 0 })
    } else if expr.contains("window.location.href") {
        json!("https://gemini.google.com/app/mock-conv-1")
    } else if expr.contains("__gbLastSentThinkingEnum") {
        json!(0)
    } else {
        json!(true)
    }
}

async fn spawn_bridge(api_key: Option<&str>, cdp_port: u16, max_concurrency: usize) -> ServerGuard {
    let port = pick_free_port();
    let bin = env!("CARGO_BIN_EXE_gemini-bridge");
    let mut cmd = Command::new(bin);
    cmd.arg("serve")
        .arg("--port")
        .arg(port.to_string())
        .arg("--cdp-port")
        .arg(cdp_port.to_string())
        .arg("--headless")
        .arg("--app-url")
        .arg("https://gemini.google.com/app")
        .arg("--permission-mode")
        .arg("bypass")
        .arg("--no-magpie-usage")
        .arg("--min-interval-ms")
        .arg("0")
        .arg("--max-concurrency")
        .arg(max_concurrency.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(key) = api_key {
        cmd.arg("--api-key").arg(key);
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = cmd.spawn().expect("spawn gemini-bridge serve");
    let guard = ServerGuard {
        child,
        port,
        cleanup_paths: Vec::new(),
    };

    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Ok(resp) = raw_http(port, "GET", "/api/status", &[], None).await {
            if resp.status > 0 {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "gemini-bridge server did not become ready on port {}",
            port
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    guard
}

#[derive(Debug)]
struct HttpResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
            .map(|(_, v)| v.as_str())
    }
}

async fn raw_http(
    port: u16,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> std::io::Result<HttpResp> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let body_bytes = body.map(|b| b.as_bytes()).unwrap_or(&[]);
    let mut req = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n",
        method, path, port
    );
    for (k, v) in extra_headers {
        req.push_str(&format!("{}: {}\r\n", k, v));
    }
    if body.is_some() {
        req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes).await?;
    }
    stream.flush().await?;

    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await?;
    let text = String::from_utf8_lossy(&buf).to_string();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let body_out = if headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked"))
    {
        decode_chunked(rest)
    } else {
        rest.to_string()
    };
    Ok(HttpResp {
        status,
        headers,
        body: body_out,
    })
}

async fn open_sse_stream(
    port: u16,
    path: &str,
    body: &str,
) -> std::io::Result<TcpStream> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nAccept: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        path,
        port,
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;
    Ok(stream)
}

fn decode_chunked(input: &str) -> String {
    let mut out = String::new();
    let mut rem = input;
    while let Some((size_hex, after_size)) = rem.split_once("\r\n") {
        let size = usize::from_str_radix(size_hex.trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        if after_size.len() < size {
            out.push_str(after_size);
            break;
        }
        out.push_str(&after_size[..size]);
        rem = after_size[size..].strip_prefix("\r\n").unwrap_or(&after_size[size..]);
    }
    out
}

async fn get_stats(port: u16) -> Value {
    let resp = raw_http(port, "GET", "/api/status", &[], None)
        .await
        .expect("GET /api/status");
    assert_eq!(resp.status, 200);
    let v: Value = serde_json::from_str(&resp.body).expect("status json");
    v["stats"].clone()
}

fn assert_cors_headers(resp: &HttpResp, ctx: &str) {
    let acao = resp
        .header("access-control-allow-origin")
        .unwrap_or_else(|| panic!("[{}] missing access-control-allow-origin, headers={:?}", ctx, resp.headers));
    assert!(!acao.is_empty(), "[{}] empty access-control-allow-origin", ctx);
    let acam = resp
        .header("access-control-allow-methods")
        .unwrap_or_else(|| panic!("[{}] missing access-control-allow-methods, headers={:?}", ctx, resp.headers));
    assert!(
        acam.to_ascii_uppercase().contains("POST") && acam.to_ascii_uppercase().contains("OPTIONS"),
        "[{}] access-control-allow-methods missing POST/OPTIONS: {}",
        ctx,
        acam
    );
    let acah = resp
        .header("access-control-allow-headers")
        .unwrap_or_else(|| panic!("[{}] missing access-control-allow-headers, headers={:?}", ctx, resp.headers));
    let acah_l = acah.to_ascii_lowercase();
    assert!(
        acah_l == "*" || (acah_l.contains("authorization") && acah_l.contains("content-type")),
        "[{}] access-control-allow-headers insufficient: {}",
        ctx,
        acah
    );
}

#[tokio::test]
async fn ac1_openai_tool_calls_and_function_call_history_fidelity() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "Summary: Cargo.toml is gemini-bridge and Shanghai is 22C.".to_string(),
        thought: String::new(),
    });
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 2).await;

    let payload = json!({
        "model": "gemini-4-neon",
        "messages": [
            {"role": "system", "content": "You are an expert assistant."},
            {"role": "user", "content": "Check Cargo.toml and Shanghai weather."},
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [
                    {
                        "id": "call_read_cargo_01",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": "{\"path\":\"Cargo.toml\",\"encoding\":\"utf-8\"}"
                        }
                    },
                    {
                        "id": "call_list_dir_02",
                        "type": "function",
                        "function": {
                            "name": "list_dir",
                            "arguments": "{\"dir\":\"src\"}"
                        }
                    }
                ]
            },
            {
                "role": "tool",
                "tool_call_id": "call_read_cargo_01",
                "name": "read_file",
                "content": "name = \"gemini-bridge\""
            },
            {
                "role": "tool",
                "tool_call_id": "call_list_dir_02",
                "name": "list_dir",
                "content": "main.rs, cli.rs"
            },
            {
                "role": "assistant",
                "content": null,
                "function_call": {
                    "name": "get_weather",
                    "arguments": "{\"city\":\"Shanghai\"}"
                }
            },
            {
                "role": "function",
                "name": "get_weather",
                "content": "22C sunny"
            },
            {"role": "user", "content": "Summarize all findings now."}
        ]
    })
    .to_string();

    let resp = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(&payload),
    )
    .await
    .expect("POST /v1/chat/completions");
    assert_eq!(resp.status, 200, "unexpected status={}, body={}", resp.status, resp.body);
    let body: Value = serde_json::from_str(&resp.body).expect("json body");
    assert!(body["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .contains("Summary"));

    let prompts = state.lock().unwrap().captured_prompts.clone();
    assert!(!prompts.is_empty(), "expected Mock CDP to capture full_prompt");
    let full_prompt = &prompts[0];

    // Verify AC1: assistant tool_calls (names, IDs, arguments), legacy function_call, and tool results preserved
    for must_have in [
        "call_read_cargo_01",
        "read_file",
        "Cargo.toml",
        "call_list_dir_02",
        "list_dir",
        "get_weather",
        "Shanghai",
        "name = \"gemini-bridge\"",
        "22C sunny",
        "Summarize all findings now.",
    ] {
        assert!(
            full_prompt.contains(must_have),
            "AC1 full_prompt missing '{}'. Captured prompt:\n{}",
            must_have,
            full_prompt
        );
    }
}

#[tokio::test]
async fn ac2_sse_disconnect_stops_turn_and_releases_slots_within_2s() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 1).await;

    // Sub-case A: OpenAI SSE mid-stream disconnect
    state.lock().unwrap().set_mode(MockTurnMode::SlowStream {
        partial_text: "Streaming chunk".to_string(),
        thought: String::new(),
    });
    let oa_stream_req = json!({
        "model": "gemini-4-neon",
        "stream": true,
        "messages": [{"role": "user", "content": "Stream forever"}]
    })
    .to_string();

    let mut s1 = open_sse_stream(server.port, "/v1/chat/completions", &oa_stream_req)
        .await
        .expect("open openai sse");
    let mut chunk_buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), s1.read(&mut chunk_buf))
        .await
        .expect("timeout waiting initial SSE bytes")
        .expect("read SSE");
    assert!(n > 0, "expected initial SSE headers/data");

    // Confirm slot is active
    let st_active = get_stats(server.port).await;
    assert_eq!(st_active["active_slots"].as_u64(), Some(1), "slot should be active: {}", st_active);

    // Drop client TCP connection abruptly
    let drop_t0 = Instant::now();
    drop(s1);

    let mut freed_ms = None;
    while drop_t0.elapsed() < Duration::from_millis(2500) {
        let st = get_stats(server.port).await;
        if st["active_slots"].as_u64() == Some(0) && st["queued"].as_u64() == Some(0) {
            freed_ms = Some(drop_t0.elapsed().as_millis());
            assert_eq!(st["cooldown_remaining_ms"].as_u64(), Some(0), "disconnect must not trigger cooldown");
            assert_eq!(st["total_errors"].as_u64(), Some(0), "disconnect must not increment total_errors");
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let elapsed_a = freed_ms.expect("AC2(A): slot was not released within 2.5s after OpenAI SSE disconnect");
    assert!(
        elapsed_a <= 2000,
        "AC2(A): OpenAI SSE disconnect took {}ms (> 2000ms limit)",
        elapsed_a
    );
    let stop_clicks = state.lock().unwrap().stop_eval_count;
    assert!(stop_clicks >= 1, "AC2(A): expected stop generation eval on web page, got {}", stop_clicks);

    // Sub-case B: Anthropic SSE disconnect while waiting for first token
    state.lock().unwrap().set_mode(MockTurnMode::HangBeforeFirstToken);
    let ant_stream_req = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "stream": true,
        "messages": [{"role": "user", "content": "Wait forever for first token"}]
    })
    .to_string();
    let s2 = open_sse_stream(server.port, "/v1/messages", &ant_stream_req)
        .await
        .expect("open anthropic sse");

    let wait_slot = Instant::now();
    loop {
        let st = get_stats(server.port).await;
        if st["active_slots"].as_u64() == Some(1) {
            break;
        }
        assert!(wait_slot.elapsed() < Duration::from_secs(5), "slot never became active for Anthropic SSE");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let drop_t1 = Instant::now();
    drop(s2);
    let mut freed_b = None;
    while drop_t1.elapsed() < Duration::from_millis(2500) {
        let st = get_stats(server.port).await;
        if st["active_slots"].as_u64() == Some(0) && st["queued"].as_u64() == Some(0) {
            freed_b = Some(drop_t1.elapsed().as_millis());
            assert_eq!(st["cooldown_remaining_ms"].as_u64(), Some(0));
            assert_eq!(st["total_errors"].as_u64(), Some(0));
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let elapsed_b = freed_b.expect("AC2(B): slot not released after Anthropic first-token wait disconnect");
    assert!(
        elapsed_b <= 2000,
        "AC2(B): Anthropic SSE disconnect took {}ms (> 2000ms limit)",
        elapsed_b
    );

    // Sub-case C: SSE disconnect while QUEUED (max_concurrency = 1, distinct session so it waits on global semaphore)
    let oa_stream_req_2 = json!({
        "model": "gemini-4-neon",
        "stream": true,
        "messages": [{"role": "user", "content": "Queued distinct session request"}]
    })
    .to_string();
    let s_hold = open_sse_stream(server.port, "/v1/chat/completions", &oa_stream_req)
        .await
        .expect("open holder sse");
    let wait_hold = Instant::now();
    loop {
        let st = get_stats(server.port).await;
        if st["active_slots"].as_u64() == Some(1) {
            break;
        }
        assert!(wait_hold.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let s_queued = open_sse_stream(server.port, "/v1/chat/completions", &oa_stream_req_2)
        .await
        .expect("open queued sse");
    let wait_q = Instant::now();
    loop {
        let st = get_stats(server.port).await;
        if st["queued"].as_u64() == Some(1) {
            break;
        }
        assert!(wait_q.elapsed() < Duration::from_secs(5), "second request never queued: {}", st);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let drop_q = Instant::now();
    drop(s_queued);
    let mut freed_q = None;
    while drop_q.elapsed() < Duration::from_millis(2500) {
        let st = get_stats(server.port).await;
        if st["queued"].as_u64() == Some(0) {
            freed_q = Some(drop_q.elapsed().as_millis());
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let elapsed_q = freed_q.expect("AC2(C): queued count did not drop to 0 after queued SSE disconnect");
    assert!(
        elapsed_q <= 2000,
        "AC2(C): queued SSE disconnect took {}ms (> 2000ms limit)",
        elapsed_q
    );

    // Release holder too
    drop(s_hold);
    let wait_clean = Instant::now();
    loop {
        let st = get_stats(server.port).await;
        if st["active_slots"].as_u64() == Some(0) && st["queued"].as_u64() == Some(0) {
            break;
        }
        assert!(wait_clean.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Sub-case D: Subsequent normal request succeeds immediately with no cooldown
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "AFTER_CANCEL_OK".to_string(),
        thought: String::new(),
    });
    let ok_req = json!({
        "model": "gemini-4-neon",
        "messages": [{"role": "user", "content": "Ping after cancel"}]
    })
    .to_string();
    let ok_resp = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(&ok_req),
    )
    .await
    .expect("post after cancel");
    assert_eq!(ok_resp.status, 200, "body={}", ok_resp.body);
    assert!(ok_resp.body.contains("AFTER_CANCEL_OK"));
}

#[tokio::test]
async fn ac3_real_gateway_count_tokens_auth_and_cors() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state).await;
    let server = spawn_bridge(Some("secret-tt130"), cdp_port, 2).await;

    for path in [
        "/v1/chat/completions",
        "/v1/messages",
        "/v1/messages/count_tokens",
        "/messages/count_tokens",
        "/v1/models",
        "/health",
    ] {
        let resp = raw_http(
            server.port,
            "OPTIONS",
            path,
            &[
                ("Origin", "http://localhost:5173"),
                ("Access-Control-Request-Method", "POST"),
                (
                    "Access-Control-Request-Headers",
                    "authorization,content-type,x-api-key,anthropic-version",
                ),
            ],
            None,
        )
        .await
        .expect("OPTIONS request");
        assert_eq!(resp.status, 204, "OPTIONS {} should return 204", path);
        assert_cors_headers(&resp, &format!("OPTIONS {}", path));
    }

    for path in ["/health", "/v1/models"] {
        let resp = raw_http(
            server.port,
            "GET",
            path,
            &[("Authorization", "Bearer secret-tt130"), ("Origin", "http://localhost:5173")],
            None,
        )
        .await
        .expect("GET request");
        assert_eq!(resp.status, 200, "GET {} should return 200", path);
        assert_cors_headers(&resp, &format!("GET {}", path));
    }

    // Management /api/* rejects untrusted cross-origin requests even on OPTIONS / GET.
    let mgmt_untrusted = raw_http(
        server.port,
        "GET",
        "/api/status",
        &[("Origin", "http://localhost:5173")],
        None,
    )
    .await
    .expect("GET /api/status cross-origin");
    assert_eq!(mgmt_untrusted.status, 403);
    assert!(mgmt_untrusted.header("access-control-allow-origin").is_none());

    let resp_404 = raw_http(
        server.port,
        "GET",
        "/v1/nonexistent_route_tt130",
        &[("Origin", "http://localhost:5173")],
        None,
    )
    .await
    .expect("GET 404");
    assert_eq!(resp_404.status, 404);
    assert_cors_headers(&resp_404, "GET 404");

    let small_payload = json!({
        "model": "claude-sonnet-4-5",
        "messages": [{"role": "user", "content": "Hello world"}]
    })
    .to_string();

    for path in ["/v1/messages/count_tokens", "/messages/count_tokens"] {
        let unauth = raw_http(
            server.port,
            "POST",
            path,
            &[("Content-Type", "application/json"), ("Origin", "http://localhost:5173")],
            Some(&small_payload),
        )
        .await
        .unwrap();
        assert_eq!(unauth.status, 401);
        assert_cors_headers(&unauth, &format!("401 {}", path));

        let wrong = raw_http(
            server.port,
            "POST",
            path,
            &[("Content-Type", "application/json"), ("x-api-key", "wrong-key")],
            Some(&small_payload),
        )
        .await
        .unwrap();
        assert_eq!(wrong.status, 401);
        assert_cors_headers(&wrong, &format!("401 wrong {}", path));

        let ok_xapi = raw_http(
            server.port,
            "POST",
            path,
            &[
                ("Content-Type", "application/json"),
                ("x-api-key", "secret-tt130"),
                ("anthropic-version", "2023-06-01"),
            ],
            Some(&small_payload),
        )
        .await
        .unwrap();
        assert_eq!(ok_xapi.status, 200, "body={}", ok_xapi.body);
        assert_cors_headers(&ok_xapi, &format!("200 x-api-key {}", path));
        let v: Value = serde_json::from_str(&ok_xapi.body).unwrap();
        let small_tokens = v["input_tokens"].as_u64().expect("input_tokens u64");
        assert!(small_tokens > 0);

        let ok_bearer = raw_http(
            server.port,
            "POST",
            path,
            &[
                ("Content-Type", "application/json"),
                ("Authorization", "Bearer secret-tt130"),
            ],
            Some(&small_payload),
        )
        .await
        .unwrap();
        assert_eq!(ok_bearer.status, 200);
        let v2: Value = serde_json::from_str(&ok_bearer.body).unwrap();
        assert_eq!(v2["input_tokens"].as_u64(), Some(small_tokens));
    }

    let rich_payload = json!({
        "model": "claude-sonnet-4-5",
        "system": [{"type": "text", "text": "You are a helpful coding assistant. 请用中文回答。"}],
        "tools": [{
            "name": "read_file",
            "description": "Read a file from disk",
            "input_schema": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }
        }],
        "messages": [
            {"role": "user", "content": "请帮我读取 Cargo.toml 并分析依赖"},
            {
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "我来读取 Cargo.toml"},
                    {"type": "tool_use", "id": "toolu_01", "name": "read_file", "input": {"path": "Cargo.toml"}}
                ]
            },
            {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "toolu_01", "content": "[package]\nname = \"gemini-bridge\""}]
            }
        ]
    })
    .to_string();

    let small_resp = raw_http(
        server.port,
        "POST",
        "/v1/messages/count_tokens",
        &[("Content-Type", "application/json"), ("x-api-key", "secret-tt130")],
        Some(&small_payload),
    )
    .await
    .unwrap();
    let rich_resp = raw_http(
        server.port,
        "POST",
        "/v1/messages/count_tokens",
        &[("Content-Type", "application/json"), ("x-api-key", "secret-tt130")],
        Some(&rich_payload),
    )
    .await
    .unwrap();
    assert_eq!(rich_resp.status, 200);
    let small_n = serde_json::from_str::<Value>(&small_resp.body).unwrap()["input_tokens"].as_u64().unwrap();
    let rich_n = serde_json::from_str::<Value>(&rich_resp.body).unwrap()["input_tokens"].as_u64().unwrap();
    assert!(rich_n > small_n, "rich {} <= small {}", rich_n, small_n);

    let bad_resp = raw_http(
        server.port,
        "POST",
        "/v1/messages/count_tokens",
        &[("Content-Type", "application/json"), ("x-api-key", "secret-tt130")],
        Some("{invalid json"),
    )
    .await
    .unwrap();
    assert!(bad_resp.status >= 400 && bad_resp.status < 500);
    assert_cors_headers(&bad_resp, "400 count_tokens");
}

#[tokio::test]
async fn ac4_tool_choice_and_tolerant_json_parsing_e2e() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 2).await;

    let oa_tools = json!([
        {
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file",
                "parameters": {
                    "type": "object",
                    "properties": { "path": { "type": "string" }, "note": { "type": "string" } },
                    "required": ["path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "list_dir",
                "description": "List a directory",
                "parameters": {
                    "type": "object",
                    "properties": { "dir": { "type": "string" } },
                    "required": ["dir"]
                }
            }
        }
    ]);

    let ant_tools = json!([
        {
            "name": "read_file",
            "description": "Read a file",
            "input_schema": {
                "type": "object",
                "properties": { "path": { "type": "string" }, "note": { "type": "string" } },
                "required": ["path"]
            }
        },
        {
            "name": "list_dir",
            "description": "List a directory",
            "input_schema": {
                "type": "object",
                "properties": { "dir": { "type": "string" } },
                "required": ["dir"]
            }
        }
    ]);

    // Case 1: Tolerant JSON with trailing commas, // comment, and raw unescaped newline in string
    let malformed_fenced = "```tool_calls\n{\n  // comment inside tool call\n  \"tool_calls\": [\n    {\n      \"name\": \"read_file\",\n      \"arguments\": {\n        \"path\": \"Cargo.toml\",\n        \"note\": \"line1\nline2\",\n      },\n    },\n  ],\n}\n```";
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: malformed_fenced.to_string(),
        thought: String::new(),
    });
    let r1 = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "tools": oa_tools,
                "messages": [{"role": "user", "content": "Read Cargo.toml"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r1.status, 200, "Case 1 body={}", r1.body);
    let j1: Value = serde_json::from_str(&r1.body).unwrap();
    assert_eq!(j1["choices"][0]["finish_reason"].as_str(), Some("tool_calls"), "Case 1: {}", j1);
    let tc1 = j1["choices"][0]["message"]["tool_calls"].as_array().expect("Case 1 tool_calls");
    assert_eq!(tc1.len(), 1);
    assert_eq!(tc1[0]["function"]["name"].as_str(), Some("read_file"));
    let args1: Value = serde_json::from_str(tc1[0]["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args1["path"].as_str(), Some("Cargo.toml"));
    assert!(args1["note"].as_str().unwrap_or("").contains("line1\nline2"));

    // Case 2: Unclosed code fence -> Anthropic tool_use
    let unclosed_fence = "```tool_calls\n{\"tool_calls\": [{\"name\": \"read_file\", \"arguments\": {\"path\": \"README.md\"}}]}";
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: unclosed_fence.to_string(),
        thought: String::new(),
    });
    let r2 = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 1024,
                "tools": ant_tools,
                "messages": [{"role": "user", "content": "Read README"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r2.status, 200, "Case 2 body={}", r2.body);
    let j2: Value = serde_json::from_str(&r2.body).unwrap();
    assert_eq!(j2["stop_reason"].as_str(), Some("tool_use"), "Case 2: {}", j2);
    let blocks2 = j2["content"].as_array().unwrap();
    assert!(blocks2.iter().any(|b| b["type"] == "tool_use" && b["name"] == "read_file" && b["input"]["path"] == "README.md"));

    // Case 3: Bare tool_calls JSON (no fence) + OpenAI nested function shape
    let bare_nested = r#"{"tool_calls": [{"type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"build.ps1\"}"}}]}"#;
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: bare_nested.to_string(),
        thought: String::new(),
    });
    let r3 = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "tools": oa_tools,
                "messages": [{"role": "user", "content": "Read build.ps1"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r3.status, 200);
    let j3: Value = serde_json::from_str(&r3.body).unwrap();
    assert_eq!(j3["choices"][0]["finish_reason"].as_str(), Some("tool_calls"), "Case 3: {}", j3);
    let tc3 = j3["choices"][0]["message"]["tool_calls"].as_array().unwrap();
    assert_eq!(tc3[0]["function"]["name"].as_str(), Some("read_file"));
    let args3: Value = serde_json::from_str(tc3[0]["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args3["path"].as_str(), Some("build.ps1"));

    // Case 4: tool_choice = "none" suppresses tool calls
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: unclosed_fence.to_string(),
        thought: String::new(),
    });
    let r4 = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "tools": oa_tools,
                "tool_choice": "none",
                "messages": [{"role": "user", "content": "Do not call any tool"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r4.status, 200);
    let j4: Value = serde_json::from_str(&r4.body).unwrap();
    assert_ne!(j4["choices"][0]["finish_reason"].as_str(), Some("tool_calls"), "Case 4 none must not emit tool_calls: {}", j4);
    assert!(j4["choices"][0]["message"].get("tool_calls").is_none() || j4["choices"][0]["message"]["tool_calls"].is_null());

    // Case 5: Specific tool_choice + parallel_tool_calls: false
    let two_calls = "```tool_calls\n{\"tool_calls\": [{\"name\": \"list_dir\", \"arguments\": {\"dir\": \"src\"}}, {\"name\": \"read_file\", \"arguments\": {\"path\": \"Cargo.toml\"}}]}\n```";
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: two_calls.to_string(),
        thought: String::new(),
    });
    let r5 = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "tools": oa_tools,
                "tool_choice": {"type": "function", "function": {"name": "read_file"}},
                "messages": [{"role": "user", "content": "Must only call read_file"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r5.status, 200);
    let j5: Value = serde_json::from_str(&r5.body).unwrap();
    let tc5 = j5["choices"][0]["message"]["tool_calls"].as_array().expect("Case 5 tool_calls");
    assert_eq!(tc5.len(), 1, "Case 5 specific tool_choice should filter to 1 call: {}", j5);
    assert_eq!(tc5[0]["function"]["name"].as_str(), Some("read_file"));

    // Case 6: Anthropic disable_parallel_tool_use: true limits 2 calls to 1
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: two_calls.to_string(),
        thought: String::new(),
    });
    let r6 = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 1024,
                "tools": ant_tools,
                "tool_choice": {"type": "any", "disable_parallel_tool_use": true},
                "messages": [{"role": "user", "content": "Call one tool only"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r6.status, 200);
    let j6: Value = serde_json::from_str(&r6.body).unwrap();
    let tool_uses: Vec<&Value> = j6["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .collect();
    assert_eq!(tool_uses.len(), 1, "Case 6 disable_parallel_tool_use must return at most 1 tool_use: {}", j6);

    // Case 7: OpenAI parallel_tool_calls: false limits 2 calls to 1
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: two_calls.to_string(),
        thought: String::new(),
    });
    let r7 = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "tools": oa_tools,
                "tool_choice": "required",
                "parallel_tool_calls": false,
                "messages": [{"role": "user", "content": "Call at most one tool"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r7.status, 200);
    let j7: Value = serde_json::from_str(&r7.body).unwrap();
    let tc7 = j7["choices"][0]["message"]["tool_calls"].as_array().expect("Case 7 tool_calls");
    assert_eq!(tc7.len(), 1, "Case 7 parallel_tool_calls=false must limit to 1 call: {}", j7);

    // Case 8: Anthropic tool_choice = {type: "none"} suppresses tool calls
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: unclosed_fence.to_string(),
        thought: String::new(),
    });
    let r8 = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 1024,
                "tools": ant_tools,
                "tool_choice": {"type": "none"},
                "messages": [{"role": "user", "content": "Do not call tools"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r8.status, 200);
    let j8: Value = serde_json::from_str(&r8.body).unwrap();
    assert_ne!(j8["stop_reason"].as_str(), Some("tool_use"), "Case 8 Anthropic none must not emit tool_use: {}", j8);

    // Case 9: Regression check (7e8b257) - duplicate identical tool calls in same turn are deduplicated
    let dup_calls = "```tool_calls\n{\"tool_calls\": [{\"name\": \"read_file\", \"arguments\": {\"path\": \"Cargo.toml\"}}, {\"name\": \"read_file\", \"arguments\": {\"path\": \"Cargo.toml\"}}]}\n```";
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: dup_calls.to_string(),
        thought: String::new(),
    });
    let r9 = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "tools": oa_tools,
                "messages": [{"role": "user", "content": "Dedup test"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r9.status, 200);
    let j9: Value = serde_json::from_str(&r9.body).unwrap();
    let tc9 = j9["choices"][0]["message"]["tool_calls"].as_array().expect("Case 9 tool_calls");
    assert_eq!(tc9.len(), 1, "Case 9 duplicate tool calls should be deduplicated: {}", j9);
}

#[tokio::test]
async fn ac4_optional_thoughts_passthrough_sync_and_sse() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 2).await;

    let thought = "Step 1: inspect arithmetic. Step 2: 2+2=4.".to_string();
    let answer = "The final answer is 4.".to_string();

    // 1. Default OpenAI sync -> NO reasoning_content
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: answer.clone(),
        thought: thought.clone(),
    });
    let oa_default = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "messages": [{"role": "user", "content": "2+2?"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(oa_default.status, 200);
    let j_od: Value = serde_json::from_str(&oa_default.body).unwrap();
    assert_eq!(j_od["choices"][0]["message"]["content"].as_str(), Some(answer.as_str()));
    assert!(
        j_od["choices"][0]["message"].get("reasoning_content").is_none()
            || j_od["choices"][0]["message"]["reasoning_content"].is_null(),
        "default OpenAI must not emit reasoning_content: {}",
        j_od
    );

    // 2. Default Anthropic sync -> NO thinking block
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: answer.clone(),
        thought: thought.clone(),
    });
    let ant_default = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 512,
                "messages": [{"role": "user", "content": "2+2?"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ant_default.status, 200);
    let j_ad: Value = serde_json::from_str(&ant_default.body).unwrap();
    assert!(
        !j_ad["content"].as_array().unwrap().iter().any(|b| b["type"] == "thinking"),
        "default Anthropic must not emit thinking block: {}",
        j_ad
    );

    // 3. Opt-in OpenAI sync (include_thoughts: true & include_reasoning: true) -> reasoning_content present
    for field in ["include_thoughts", "include_reasoning"] {
        state.lock().unwrap().set_mode(MockTurnMode::Instant {
            text: answer.clone(),
            thought: thought.clone(),
        });
        let mut req_val = json!({
            "model": "gemini-4-neon",
            "messages": [{"role": "user", "content": "2+2 with thoughts?"}]
        });
        req_val[field] = json!(true);
        let resp = raw_http(
            server.port,
            "POST",
            "/v1/chat/completions",
            &[("Content-Type", "application/json")],
            Some(&req_val.to_string()),
        )
        .await
        .unwrap();
        assert_eq!(resp.status, 200);
        let j: Value = serde_json::from_str(&resp.body).unwrap();
        let rc = j["choices"][0]["message"]["reasoning_content"].as_str().unwrap_or("");
        assert!(
            rc.contains("Step 1: inspect arithmetic"),
            "OpenAI sync with {}=true missing reasoning_content: {}",
            field,
            j
        );
        assert_eq!(j["choices"][0]["message"]["content"].as_str(), Some(answer.as_str()));
    }

    // 4. Opt-in OpenAI SSE (stream: true, include_thoughts: true) -> delta.reasoning_content & delta.content
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: answer.clone(),
        thought: thought.clone(),
    });
    let oa_sse = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "stream": true,
                "include_thoughts": true,
                "messages": [{"role": "user", "content": "2+2 sse thoughts?"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(oa_sse.status, 200);
    assert_cors_headers(&oa_sse, "OpenAI SSE");
    assert!(
        oa_sse.body.contains("reasoning_content") && oa_sse.body.contains("Step 1: inspect arithmetic"),
        "OpenAI SSE missing reasoning_content delta: {}",
        oa_sse.body
    );
    assert!(
        oa_sse.body.contains("The final answer is 4."),
        "OpenAI SSE missing content delta: {}",
        oa_sse.body
    );

    // 4b. Default OpenAI SSE (no include_thoughts) -> NO reasoning_content
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: answer.clone(),
        thought: thought.clone(),
    });
    let oa_sse_default = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "stream": true,
                "messages": [{"role": "user", "content": "2+2 sse default?"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(oa_sse_default.status, 200);
    assert!(
        !oa_sse_default.body.contains("reasoning_content"),
        "Default OpenAI SSE must not emit reasoning_content: {}",
        oa_sse_default.body
    );

    // 5. Opt-in Anthropic sync (thinking: {type: enabled}) -> thinking + text blocks
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: answer.clone(),
        thought: thought.clone(),
    });
    let ant_sync = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 1024,
                "thinking": {"type": "enabled", "budget_tokens": 2048},
                "messages": [{"role": "user", "content": "2+2 anthropic thinking?"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ant_sync.status, 200);
    let j_as: Value = serde_json::from_str(&ant_sync.body).unwrap();
    let blocks = j_as["content"].as_array().unwrap();
    assert!(
        blocks.iter().any(|b| b["type"] == "thinking" && b["thinking"].as_str().unwrap_or("").contains("Step 1: inspect arithmetic")),
        "Anthropic sync missing thinking block: {}",
        j_as
    );
    assert!(
        blocks.iter().any(|b| b["type"] == "text" && b["text"].as_str() == Some(answer.as_str())),
        "Anthropic sync missing text block: {}",
        j_as
    );

    // 6. Opt-in Anthropic SSE (stream: true, thinking: {type: enabled}) -> thinking_delta & text_delta
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: answer.clone(),
        thought: thought.clone(),
    });
    let ant_sse = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 1024,
                "stream": true,
                "thinking": {"type": "enabled", "budget_tokens": 2048},
                "messages": [{"role": "user", "content": "2+2 anthropic sse thinking?"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ant_sse.status, 200);
    assert!(
        ant_sse.body.contains("thinking_delta") && ant_sse.body.contains("Step 1: inspect arithmetic"),
        "Anthropic SSE missing thinking_delta: {}",
        ant_sse.body
    );
    assert!(
        ant_sse.body.contains("text_delta") && ant_sse.body.contains("The final answer is 4."),
        "Anthropic SSE missing text_delta: {}",
        ant_sse.body
    );

    // 7. Default Anthropic SSE (no thinking opt-in) -> NO thinking_delta
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: answer.clone(),
        thought: thought.clone(),
    });
    let ant_sse_default = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 1024,
                "stream": true,
                "messages": [{"role": "user", "content": "2+2 anthropic sse default?"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ant_sse_default.status, 200);
    assert!(
        !ant_sse_default.body.contains("thinking_delta"),
        "Default Anthropic SSE must not emit thinking_delta: {}",
        ant_sse_default.body
    );
}

#[tokio::test]
async fn ac1_and_ac4_additional_edge_cases() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 2).await;

    // 1. AC1: assistant message with BOTH non-null content AND tool_calls preserves both in full_prompt
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "Done.".to_string(),
        thought: String::new(),
    });
    let resp1 = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "messages": [
                    {"role": "user", "content": "Inspect build.bat"},
                    {
                        "role": "assistant",
                        "content": "I will read build.bat first.",
                        "tool_calls": [{
                            "id": "call_both_01",
                            "type": "function",
                            "function": {"name": "read_file", "arguments": "{\"path\":\"build.bat\"}"}
                        }]
                    },
                    {"role": "tool", "tool_call_id": "call_both_01", "name": "read_file", "content": "@echo off"},
                    {"role": "user", "content": "Continue"}
                ]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(resp1.status, 200);
    let p1 = state.lock().unwrap().captured_prompts.last().cloned().unwrap_or_default();
    for s in ["I will read build.bat first.", "call_both_01", "read_file", "build.bat", "@echo off"] {
        assert!(p1.contains(s), "AC1 combined content+tool_calls missing '{}' in prompt:\n{}", s, p1);
    }

    // 2. AC4: Anthropic specific tool_choice {type: "tool", name: "read_file"} filters out other tools
    let ant_tools = json!([
        {
            "name": "read_file",
            "description": "Read a file",
            "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}
        },
        {
            "name": "list_dir",
            "description": "List a directory",
            "input_schema": {"type": "object", "properties": {"dir": {"type": "string"}}, "required": ["dir"]}
        }
    ]);
    let block_comment_two_calls = "```tool_calls\n{\n  /* block comment */\n  \"tool_calls\": [\n    {\"name\": \"list_dir\", \"arguments\": {\"dir\": \"src\"}},\n    {\"name\": \"read_file\", \"arguments\": {\"path\": \"Cargo.toml\"}},\n  ]\n}\n```";
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: block_comment_two_calls.to_string(),
        thought: String::new(),
    });
    let resp2 = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 1024,
                "tools": ant_tools,
                "tool_choice": {"type": "tool", "name": "read_file"},
                "messages": [{"role": "user", "content": "Only call read_file"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(resp2.status, 200, "body={}", resp2.body);
    let j2: Value = serde_json::from_str(&resp2.body).unwrap();
    let tool_uses: Vec<&Value> = j2["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .collect();
    assert_eq!(tool_uses.len(), 1, "Anthropic specific tool_choice should filter to 1 tool_use: {}", j2);
    assert_eq!(tool_uses[0]["name"].as_str(), Some("read_file"));
}

#[tokio::test]
async fn ac1_to_ac4_extended_edge_cases_and_streaming_tool_choice() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(Some("key-edge"), cdp_port, 1).await;
    let auth_oa = [("Content-Type", "application/json"), ("Authorization", "Bearer key-edge")];
    let auth_ant = [("Content-Type", "application/json"), ("x-api-key", "key-edge")];

    // 1. AC1 edge: assistant with omitted content field + Unicode/nested JSON args + streaming OpenAI
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "Streamed after multi-round tools".to_string(),
        thought: String::new(),
    });
    let r_oa_stream_hist = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &auth_oa,
        Some(
            &json!({
                "model": "gemini-4-neon",
                "stream": true,
                "messages": [
                    {"role": "user", "content": "查一下中文文件"},
                    {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call_cn_01",
                            "type": "function",
                            "function": {
                                "name": "read_file",
                                "arguments": "{\"path\":\"docs/说明.md\",\"note\":\"含\\\"引号\\\"\"}"
                            }
                        }]
                    },
                    {
                        "role": "tool",
                        "tool_call_id": "call_cn_01",
                        "name": "read_file",
                        "content": "第一行内容"
                    },
                    {"role": "user", "content": "继续总结"}
                ]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r_oa_stream_hist.status, 200, "body={}", r_oa_stream_hist.body);
    assert_cors_headers(&r_oa_stream_hist, "OpenAI SSE with auth");
    let p_hist = state.lock().unwrap().captured_prompts.last().cloned().unwrap_or_default();
    for must in ["call_cn_01", "read_file", "docs/说明.md", "第一行内容", "继续总结"] {
        assert!(p_hist.contains(must), "AC1 stream history missing '{}' in:\n{}", must, p_hist);
    }

    // 2. AC3 edge: count_tokens with plain string system, thinking, tool_choice + Anthropic SSE CORS
    let ct_resp = raw_http(
        server.port,
        "POST",
        "/v1/messages/count_tokens",
        &auth_ant,
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "system": "You are a concise assistant.",
                "thinking": {"type": "enabled", "budget_tokens": 1024},
                "tool_choice": {"type": "auto"},
                "messages": [{"role": "user", "content": "Hello count_tokens"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ct_resp.status, 200, "count_tokens with extra fields failed: {}", ct_resp.body);
    assert_cors_headers(&ct_resp, "count_tokens extra fields");
    let ct_json: Value = serde_json::from_str(&ct_resp.body).unwrap();
    assert!(ct_json["input_tokens"].as_u64().unwrap_or(0) > 0);

    // 3. AC4 edge: streaming OpenAI & Anthropic respect tool_choice (specific + disable_parallel + none)
    let oa_tools = json!([
        {"type": "function", "function": {"name": "read_file", "description": "Read", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}},
        {"type": "function", "function": {"name": "list_dir", "description": "List", "parameters": {"type": "object", "properties": {"dir": {"type": "string"}}}}}
    ]);
    let ant_tools = json!([
        {"name": "read_file", "description": "Read", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}},
        {"name": "list_dir", "description": "List", "input_schema": {"type": "object", "properties": {"dir": {"type": "string"}}}}
    ]);
    let two_calls = "```tool_calls\n{\"tool_calls\": [{\"name\": \"list_dir\", \"arguments\": {\"dir\": \"src\"}}, {\"name\": \"read_file\", \"arguments\": {\"path\": \"Cargo.toml\"}}]}\n```";

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: two_calls.to_string(),
        thought: String::new(),
    });
    let r_oa_sse_tc = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &auth_oa,
        Some(
            &json!({
                "model": "gemini-4-neon",
                "stream": true,
                "tools": oa_tools,
                "tool_choice": {"type": "function", "function": {"name": "read_file"}},
                "messages": [{"role": "user", "content": "Stream specific tool"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r_oa_sse_tc.status, 200);
    assert!(r_oa_sse_tc.body.contains("read_file"), "OpenAI SSE specific tool missing read_file: {}", r_oa_sse_tc.body);
    assert!(!r_oa_sse_tc.body.contains("list_dir"), "OpenAI SSE specific tool leaked list_dir: {}", r_oa_sse_tc.body);

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: two_calls.to_string(),
        thought: String::new(),
    });
    let r_ant_sse_tc = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &auth_ant,
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 1024,
                "stream": true,
                "tools": ant_tools,
                "tool_choice": {"type": "tool", "name": "read_file"},
                "messages": [{"role": "user", "content": "Anthropic stream specific tool"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r_ant_sse_tc.status, 200);
    assert_cors_headers(&r_ant_sse_tc, "Anthropic SSE");
    assert!(r_ant_sse_tc.body.contains("read_file"), "Anthropic SSE specific tool missing read_file: {}", r_ant_sse_tc.body);
    assert!(!r_ant_sse_tc.body.contains("list_dir"), "Anthropic SSE specific tool leaked list_dir: {}", r_ant_sse_tc.body);

    // 4. AC4 edge: explicit thinking disabled / include_thoughts: false must NOT emit thoughts
    let thought = "Secret internal reasoning".to_string();
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "Visible answer".to_string(),
        thought: thought.clone(),
    });
    let r_ant_disabled = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &auth_ant,
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 512,
                "thinking": {"type": "disabled"},
                "messages": [{"role": "user", "content": "No thinking please"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r_ant_disabled.status, 200);
    assert!(!r_ant_disabled.body.contains("Secret internal reasoning"), "thinking.disabled leaked thought: {}", r_ant_disabled.body);

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "Visible answer".to_string(),
        thought: thought.clone(),
    });
    let r_oa_disabled = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &auth_oa,
        Some(
            &json!({
                "model": "gemini-4-neon",
                "include_thoughts": false,
                "include_reasoning": false,
                "messages": [{"role": "user", "content": "No reasoning please"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r_oa_disabled.status, 200);
    assert!(!r_oa_disabled.body.contains("Secret internal reasoning"), "include_thoughts=false leaked thought: {}", r_oa_disabled.body);

    // 5. AC2 edge: Anthropic SSE mid-stream disconnect triggers Stop & releases slot <= 2s
    let stops_before = state.lock().unwrap().stop_eval_count;
    state.lock().unwrap().set_mode(MockTurnMode::SlowStream {
        partial_text: "Anthropic streaming".to_string(),
        thought: String::new(),
    });
    let ant_stream_body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "stream": true,
        "messages": [{"role": "user", "content": "Stream Anthropic forever"}]
    })
    .to_string();
    let mut s_ant = TcpStream::connect(("127.0.0.1", server.port)).await.unwrap();
    let req = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nx-api-key: key-edge\r\nAccept: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        server.port,
        ant_stream_body.len(),
        ant_stream_body
    );
    s_ant.write_all(req.as_bytes()).await.unwrap();
    s_ant.flush().await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), s_ant.read(&mut buf))
        .await
        .expect("timeout reading initial Anthropic SSE")
        .unwrap();
    assert!(n > 0);
    let t0 = Instant::now();
    drop(s_ant);
    let mut freed = None;
    while t0.elapsed() < Duration::from_millis(2500) {
        let st = get_stats(server.port).await;
        if st["active_slots"].as_u64() == Some(0) && st["queued"].as_u64() == Some(0) {
            freed = Some(t0.elapsed().as_millis());
            assert_eq!(st["cooldown_remaining_ms"].as_u64(), Some(0));
            assert_eq!(st["total_errors"].as_u64(), Some(0));
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let elapsed = freed.expect("Anthropic mid-stream disconnect did not release slot within 2.5s");
    assert!(elapsed <= 2000, "Anthropic mid-stream disconnect took {}ms (> 2000ms)", elapsed);
    assert!(
        state.lock().unwrap().stop_eval_count > stops_before,
        "Anthropic mid-stream disconnect did not invoke web stop"
    );
}

#[tokio::test]
async fn p1_r1_review_fixes_e2e_regression() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    // Default launch WITHOUT api-key (directly exercises P1.2 default management boundary)
    let server = spawn_bridge(None, cdp_port, 2).await;

    // --- P1.2: Default launch blocks untrusted cross-origin /api/* while protocol CORS stays open ---
    let evil_traces = raw_http(
        server.port,
        "GET",
        "/api/traces",
        &[("Origin", "https://evil.example")],
        None,
    )
    .await
    .unwrap();
    assert_eq!(evil_traces.status, 403);
    assert!(evil_traces.header("access-control-allow-origin").is_none());

    let evil_mutate = raw_http(
        server.port,
        "POST",
        "/api/permissions/mode",
        &[
            ("Origin", "https://evil.example"),
            ("Content-Type", "application/json"),
        ],
        Some(r#"{"mode":"deny"}"#),
    )
    .await
    .unwrap();
    assert_eq!(evil_mutate.status, 403);
    assert!(evil_mutate.header("access-control-allow-origin").is_none());

    // Confirm mode stayed "bypass" via local non-browser call (no Origin)
    let local_perm = raw_http(server.port, "GET", "/api/permissions", &[], None)
        .await
        .unwrap();
    assert_eq!(local_perm.status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&local_perm.body).unwrap()["permission_mode"],
        json!("bypass")
    );

    // Protocol endpoint still allows browser SDK CORS
    let proto_opt = raw_http(
        server.port,
        "OPTIONS",
        "/v1/messages/count_tokens",
        &[
            ("Origin", "https://web-sdk.example"),
            ("Access-Control-Request-Method", "POST"),
        ],
        None,
    )
    .await
    .unwrap();
    assert_eq!(proto_opt.status, 204);
    assert_cors_headers(&proto_opt, "P1.2 protocol OPTIONS");

    // --- P1.1(A): Late-appearing Stop button after Send is caught & confirmed within 2s ---
    {
        let mut g = state.lock().unwrap();
        g.stop_appear_after_attempts = 2; // First 2 stop clicks see {clicked:false}, 3rd succeeds
        g.set_mode(MockTurnMode::SlowStream {
            partial_text: "Generating with late stop".into(),
            thought: String::new(),
        });
    }
    let clicked_before = state.lock().unwrap().stop_clicked_count;
    let stream_req = json!({
        "model": "gemini-4-neon",
        "stream": true,
        "messages": [{"role": "user", "content": "Late stop test"}]
    })
    .to_string();
    let mut s_late = open_sse_stream(server.port, "/v1/chat/completions", &stream_req)
        .await
        .unwrap();
    let mut tmp = vec![0u8; 4096];
    let _ = tokio::time::timeout(Duration::from_secs(5), s_late.read(&mut tmp))
        .await
        .unwrap()
        .unwrap();
    let t_drop = Instant::now();
    drop(s_late);
    let mut freed = None;
    while t_drop.elapsed() < Duration::from_millis(2500) {
        let st = get_stats(server.port).await;
        if st["active_slots"].as_u64() == Some(0) && st["queued"].as_u64() == Some(0) {
            freed = Some(t_drop.elapsed().as_millis());
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(freed.expect("late Stop slot release") <= 2000);
    assert!(
        state.lock().unwrap().stop_clicked_count > clicked_before,
        "late Stop button must actually receive a confirmed click"
    );

    // --- P1.1(B): Cancelling SSE during Project permission wait removes pending entry immediately ---
    let set_proj = raw_http(
        server.port,
        "POST",
        "/api/permissions/mode",
        &[("Content-Type", "application/json")],
        Some(r#"{"mode":"project"}"#),
    )
    .await
    .unwrap();
    assert_eq!(set_proj.status, 200);
    state.lock().unwrap().set_mode(MockTurnMode::PendingPermissionCard);
    let proj_req = json!({
        "model": "gemini-4-neon",
        "stream": true,
        "messages": [{"role": "user", "content": "Trigger projected permission card"}]
    })
    .to_string();
    let s_proj = open_sse_stream(server.port, "/v1/chat/completions", &proj_req)
        .await
        .unwrap();
    // Wait for pending permission to appear
    let wait_p = Instant::now();
    let mut pending_id = None;
    while wait_p.elapsed() < Duration::from_secs(5) {
        let pr = raw_http(server.port, "GET", "/api/permissions", &[], None)
            .await
            .unwrap();
        let pv: Value = serde_json::from_str(&pr.body).unwrap();
        if let Some(id) = pv["pending"].as_array().and_then(|a| a.first()).and_then(|x| x["id"].as_str()) {
            pending_id = Some(id.to_string());
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let pending_id = pending_id.expect("projected permission prompt should appear");
    let t_cancel_p = Instant::now();
    drop(s_proj);
    let mut cleared = false;
    while t_cancel_p.elapsed() < Duration::from_millis(2500) {
        let pr = raw_http(server.port, "GET", "/api/permissions", &[], None)
            .await
            .unwrap();
        let pv: Value = serde_json::from_str(&pr.body).unwrap();
        let st = get_stats(server.port).await;
        if pv["pending"].as_array().map(|a| a.is_empty()).unwrap_or(false)
            && st["active_slots"].as_u64() == Some(0)
        {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(cleared, "pending projected permission and active slot must clear within 2s on SSE cancel");
    // Late decision for cancelled prompt must NOT succeed (404)
    let late_dec = raw_http(
        server.port,
        "POST",
        &format!("/api/permissions/{pending_id}/decision"),
        &[("Content-Type", "application/json")],
        Some(r#"{"decision":"allow"}"#),
    )
    .await
    .unwrap();
    assert_eq!(late_dec.status, 404);
    let _ = raw_http(
        server.port,
        "POST",
        "/api/permissions/mode",
        &[("Content-Type", "application/json")],
        Some(r#"{"mode":"bypass"}"#),
    )
    .await
    .unwrap();

    // --- P1.3: Specific tool rejecting wrong tool & required rejecting plain text (sync + SSE) ---
    let tools_oa = json!([
        {"type": "function", "function": {"name": "bash", "description": "Shell", "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}}},
        {"type": "function", "function": {"name": "read", "description": "Read", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}}
    ]);
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "```json\n{\"tool_calls\":[{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}]}\n```".into(),
        thought: String::new(),
    });
    let wrong_spec = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "tools": tools_oa,
                "tool_choice": {"type": "function", "function": {"name": "read"}},
                "messages": [{"role": "user", "content": "Read file"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(wrong_spec.status, 502, "specific(read) with only bash call must fail, got: {}", wrong_spec.body);

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "Just plain text without any tool call".into(),
        thought: String::new(),
    });
    let req_violated_sse = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "stream": true,
                "tools": tools_oa,
                "tool_choice": "required",
                "messages": [{"role": "user", "content": "Must call tool"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert!(
        req_violated_sse.status >= 400 || req_violated_sse.body.contains("\"error\""),
        "required violation in SSE must surface error, got status={} body={}",
        req_violated_sse.status,
        req_violated_sse.body
    );
    assert!(
        !req_violated_sse.body.contains("Just plain text without any tool call"),
        "required violation must not leak plain prose in SSE: {}",
        req_violated_sse.body
    );

    // --- P1.4: Streaming prose + bare JSON tool call does NOT leak bare JSON into prose deltas ---
    state.lock().unwrap().set_mode(MockTurnMode::TwoStepStream {
        step1_text: "Checking now. ".into(),
        step1_thought: String::new(),
        step2_text: "Checking now. {\"tool_calls\":[{\"name\":\"bash\",\"arguments\":{\"command\":\"echo bare_ok\"}}]}".into(),
        step2_thought: String::new(),
    });
    let bare_oa_sse = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "stream": true,
                "tools": tools_oa,
                "messages": [{"role": "user", "content": "Run bare json check"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(bare_oa_sse.status, 200);
    let mut oa_prose = String::new();
    let mut oa_tool_count = 0usize;
    for line in bare_oa_sse.body.lines() {
        if let Some(data) = line.strip_prefix("data: ") {
            if data == "[DONE]" {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                if let Some(c) = v.pointer("/choices/0/delta/content").and_then(|x| x.as_str()) {
                    oa_prose.push_str(c);
                }
                if let Some(arr) = v.pointer("/choices/0/delta/tool_calls").and_then(|x| x.as_array()) {
                    oa_tool_count += arr.len();
                }
            }
        }
    }
    assert_eq!(oa_prose.trim(), "Checking now.", "bare JSON leaked into OpenAI SSE prose: {oa_prose:?}");
    assert_eq!(oa_tool_count, 1, "expected exactly 1 structured tool call in OpenAI SSE");

    // --- P1.5: Anthropic SSE preserves late thoughts after text started + emits signature_delta ---
    state.lock().unwrap().set_mode(MockTurnMode::TwoStepStream {
        step1_text: "First answer part. ".into(),
        step1_thought: "Initial thought.".into(),
        step2_text: "First answer part. Second answer part.".into(),
        step2_thought: "Initial thought.\nLate thought after text.".into(),
    });
    let late_th_sse = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 1024,
                "stream": true,
                "thinking": {"type": "enabled", "budget_tokens": 8000},
                "messages": [{"role": "user", "content": "Think across two steps"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(late_th_sse.status, 200);
    assert!(late_th_sse.body.contains("Initial thought."), "missing initial thought:\n{}", late_th_sse.body);
    assert!(late_th_sse.body.contains("Late thought after text."), "late thought after text was dropped:\n{}", late_th_sse.body);
    assert!(late_th_sse.body.contains("signature_delta"), "missing signature_delta:\n{}", late_th_sse.body);
    assert!(late_th_sse.body.contains("First answer part."));
    assert!(late_th_sse.body.contains("Second answer part."));
}

#[tokio::test]
async fn tt136_ac1_multi_round_order_and_edge_shapes() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "Multi-round summary complete.".to_string(),
        thought: String::new(),
    });
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 2).await;

    let payload = json!({
        "model": "gemini-4-neon",
        "messages": [
            {"role": "user", "content": "Run two sequential tools."},
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_seq_1",
                    "type": "function",
                    "function": {
                        "name": "tool_alpha",
                        "arguments": "{}"
                    }
                }]
            },
            {
                "role": "tool",
                "tool_call_id": "call_seq_1",
                "name": "tool_alpha",
                "content": [{"type": "text", "text": "RESULT_ALPHA_ARRAY"}]
            },
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_seq_2",
                    "type": "function",
                    "function": {
                        "name": "tool_beta",
                        "arguments": "{\"nested\":{\"items\":[1,2,3]}}"
                    }
                }]
            },
            {
                "role": "tool",
                "tool_call_id": "call_seq_2",
                "name": "tool_beta",
                "content": "RESULT_BETA_PLAIN"
            },
            {
                "role": "assistant",
                "content": null,
                "tool_calls": []
            },
            {"role": "user", "content": "FINAL_ORDER_CHECK"}
        ]
    })
    .to_string();

    let resp = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(&payload),
    )
    .await
    .expect("POST multi-round");
    assert_eq!(resp.status, 200, "status={}, body={}", resp.status, resp.body);

    let full_prompt = state
        .lock()
        .unwrap()
        .captured_prompts
        .last()
        .cloned()
        .expect("captured prompt");

    let idx_c1 = full_prompt.find("call_seq_1").expect("missing call_seq_1");
    let idx_r1 = full_prompt.find("RESULT_ALPHA_ARRAY").expect("missing RESULT_ALPHA_ARRAY");
    let idx_c2 = full_prompt.find("call_seq_2").expect("missing call_seq_2");
    let idx_r2 = full_prompt.find("RESULT_BETA_PLAIN").expect("missing RESULT_BETA_PLAIN");
    let idx_end = full_prompt.find("FINAL_ORDER_CHECK").expect("missing FINAL_ORDER_CHECK");

    assert!(
        idx_c1 < idx_r1 && idx_r1 < idx_c2 && idx_c2 < idx_r2 && idx_r2 < idx_end,
        "Multi-round tool order broken: c1={idx_c1}, r1={idx_r1}, c2={idx_c2}, r2={idx_r2}, end={idx_end}\nPrompt:\n{full_prompt}"
    );
    assert!(full_prompt.contains("tool_alpha"));
    assert!(full_prompt.contains("tool_beta"));
    assert!(full_prompt.contains("[1,2,3]") || full_prompt.contains("[1, 2, 3]"));
}

#[tokio::test]
async fn tt136_ac2_openai_first_token_and_anthropic_queued_disconnect_2s() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 1).await;

    // 1. OpenAI SSE disconnect while waiting for first token
    state.lock().unwrap().set_mode(MockTurnMode::HangBeforeFirstToken);
    let oa_hang = json!({
        "model": "gemini-4-neon",
        "stream": true,
        "messages": [{"role": "user", "content": "OpenAI hang before first token"}]
    })
    .to_string();
    let s_oa = open_sse_stream(server.port, "/v1/chat/completions", &oa_hang)
        .await
        .expect("open oa hang sse");

    let wait_act = Instant::now();
    loop {
        let st = get_stats(server.port).await;
        if st["active_slots"].as_u64() == Some(1) {
            break;
        }
        assert!(wait_act.elapsed() < Duration::from_secs(5), "oa slot never active: {st}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let t0 = Instant::now();
    drop(s_oa);
    let mut freed_oa = None;
    while t0.elapsed() < Duration::from_millis(2500) {
        let st = get_stats(server.port).await;
        if st["active_slots"].as_u64() == Some(0) && st["queued"].as_u64() == Some(0) {
            freed_oa = Some(t0.elapsed().as_millis());
            assert_eq!(st["total_errors"].as_u64(), Some(0));
            assert_eq!(st["cooldown_remaining_ms"].as_u64(), Some(0));
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let ms_oa = freed_oa.expect("OpenAI first-token disconnect did not free slot within 2.5s");
    assert!(ms_oa <= 2000, "OpenAI first-token disconnect took {ms_oa}ms (> 2000ms)");

    // 2. Anthropic SSE disconnect while QUEUED (queued=1)
    let s_hold = open_sse_stream(server.port, "/v1/chat/completions", &oa_hang)
        .await
        .expect("open holder");
    let wait_h = Instant::now();
    loop {
        let st = get_stats(server.port).await;
        if st["active_slots"].as_u64() == Some(1) {
            break;
        }
        assert!(wait_h.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let ant_queued = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 512,
        "stream": true,
        "messages": [{"role": "user", "content": "Anthropic queued distinct session"}]
    })
    .to_string();
    let s_ant_q = open_sse_stream(server.port, "/v1/messages", &ant_queued)
        .await
        .expect("open anthropic queued sse");
    let wait_q = Instant::now();
    loop {
        let st = get_stats(server.port).await;
        if st["queued"].as_u64() == Some(1) {
            break;
        }
        assert!(wait_q.elapsed() < Duration::from_secs(5), "anthropic request never queued: {st}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let t1 = Instant::now();
    drop(s_ant_q);
    let mut freed_q = None;
    while t1.elapsed() < Duration::from_millis(2500) {
        let st = get_stats(server.port).await;
        if st["queued"].as_u64() == Some(0) {
            freed_q = Some(t1.elapsed().as_millis());
            assert_eq!(st["total_errors"].as_u64(), Some(0));
            assert_eq!(st["cooldown_remaining_ms"].as_u64(), Some(0));
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let ms_q = freed_q.expect("Anthropic queued disconnect did not clear queued count");
    assert!(ms_q <= 2000, "Anthropic queued disconnect took {ms_q}ms (> 2000ms)");

    drop(s_hold);
    let wait_clean = Instant::now();
    loop {
        let st = get_stats(server.port).await;
        if st["active_slots"].as_u64() == Some(0) && st["queued"].as_u64() == Some(0) {
            break;
        }
        assert!(wait_clean.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // 3. Subsequent Anthropic sync request succeeds immediately
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "ANTHROPIC_AFTER_CANCEL_OK".to_string(),
        thought: String::new(),
    });
    let ok_ant = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 256,
                "messages": [{"role": "user", "content": "Ping Anthropic after cancel"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ok_ant.status, 200, "body={}", ok_ant.body);
    assert!(ok_ant.body.contains("ANTHROPIC_AFTER_CANCEL_OK"));
}

#[tokio::test]
async fn tt136_ac3_no_apikey_count_tokens_and_error_cors() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 2).await;

    // 1. No-api-key mode: count_tokens works without auth headers on both paths
    let short_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [{"role": "user", "content": "hi"}]
    })
    .to_string();
    let long_body = json!({
        "model": "claude-sonnet-4-5",
        "system": "You are a Rust systems programmer.",
        "messages": [{"role": "user", "content": "请详细分析 Rust 异步运行时与任务取消机制。".repeat(20)}]
    })
    .to_string();

    for path in ["/v1/messages/count_tokens", "/messages/count_tokens"] {
        let r_short = raw_http(
            server.port,
            "POST",
            path,
            &[("Content-Type", "application/json"), ("Origin", "http://localhost:3000")],
            Some(&short_body),
        )
        .await
        .unwrap();
        assert_eq!(r_short.status, 200, "path={path}, body={}", r_short.body);
        assert_cors_headers(&r_short, &format!("no-key 200 {path}"));
        let n_short = serde_json::from_str::<Value>(&r_short.body).unwrap()["input_tokens"]
            .as_u64()
            .unwrap();

        let r_long = raw_http(
            server.port,
            "POST",
            path,
            &[("Content-Type", "application/json"), ("Origin", "http://localhost:3000")],
            Some(&long_body),
        )
        .await
        .unwrap();
        assert_eq!(r_long.status, 200);
        let n_long = serde_json::from_str::<Value>(&r_long.body).unwrap()["input_tokens"]
            .as_u64()
            .unwrap();
        assert!(n_long > n_short, "long({n_long}) should exceed short({n_short}) on {path}");
    }

    // 2. OPTIONS on unknown non-/api route still returns 204 + CORS
    let opt_unknown = raw_http(
        server.port,
        "OPTIONS",
        "/v1/nonexistent_tt136",
        &[
            ("Origin", "http://localhost:3000"),
            ("Access-Control-Request-Method", "POST"),
        ],
        None,
    )
    .await
    .unwrap();
    assert_eq!(opt_unknown.status, 204);
    assert_cors_headers(&opt_unknown, "OPTIONS unknown /v1 route");

    // 3. 400 invalid JSON on OpenAI / Anthropic carries CORS headers
    for path in ["/v1/chat/completions", "/v1/messages"] {
        let r_400 = raw_http(
            server.port,
            "POST",
            path,
            &[("Content-Type", "application/json"), ("Origin", "http://localhost:3000")],
            Some("{broken_json"),
        )
        .await
        .unwrap();
        assert!(r_400.status >= 400 && r_400.status < 500, "expected 4xx on {path}, got {}", r_400.status);
        assert_cors_headers(&r_400, &format!("400 {path}"));
    }

    // 4. 502 tool_choice violation response also carries CORS headers
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "Plain text violating required tool_choice".to_string(),
        thought: String::new(),
    });
    let r_502 = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json"), ("Origin", "http://localhost:3000")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "tools": [{"type": "function", "function": {"name": "read_file", "description": "Read", "parameters": {"type": "object"}}}],
                "tool_choice": "required",
                "messages": [{"role": "user", "content": "Must call read_file"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r_502.status, 502, "expected 502 on required violation, got {}: {}", r_502.status, r_502.body);
    assert_cors_headers(&r_502, "502 required violation");
}

#[tokio::test]
async fn tt136_ac4_tolerant_json_url_in_string_tool_choice_violations_and_thoughts_with_tools() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 2).await;

    let oa_tools = json!([
        {
            "type": "function",
            "function": {
                "name": "fetch_doc",
                "description": "Fetch URL or glob",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": {"type": "string"},
                        "glob": {"type": "string"},
                        "note": {"type": "string"}
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "list_dir",
                "description": "List dir",
                "parameters": {"type": "object", "properties": {"dir": {"type": "string"}}}
            }
        }
    ]);
    let ant_tools = json!([
        {
            "name": "fetch_doc",
            "description": "Fetch URL or glob",
            "input_schema": {
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "glob": {"type": "string"},
                    "note": {"type": "string"}
                }
            }
        },
        {
            "name": "list_dir",
            "description": "List dir",
            "input_schema": {"type": "object", "properties": {"dir": {"type": "string"}}}
        }
    ]);

    // 1. Comment-like sequences (// and /* */) INSIDE JSON strings must NOT be stripped!
    let tricky_json = "Sure, calling now:\n{\"tool_calls\": [\n  // real outer line comment\n  {\n    \"name\": \"fetch_doc\",\n    \"arguments\": {\n      \"url\": \"https://example.com/a//b\",\n      \"glob\": \"src/*/*.rs\",\n      \"note\": \"lineA\nlineB\",\n    },\n  },\n]}\nDone.";
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: tricky_json.to_string(),
        thought: String::new(),
    });
    let r_tricky = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "tools": oa_tools,
                "messages": [{"role": "user", "content": "Fetch doc with URL and glob"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r_tricky.status, 200, "body={}", r_tricky.body);
    let j_tricky: Value = serde_json::from_str(&r_tricky.body).unwrap();
    assert_eq!(j_tricky["choices"][0]["finish_reason"].as_str(), Some("tool_calls"), "j={}", j_tricky);
    let tc = j_tricky["choices"][0]["message"]["tool_calls"].as_array().unwrap();
    assert_eq!(tc.len(), 1);
    let args: Value = serde_json::from_str(tc[0]["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args["url"].as_str(), Some("https://example.com/a//b"), "URL corrupted: {args}");
    assert_eq!(args["glob"].as_str(), Some("src/*/*.rs"), "glob corrupted: {args}");
    assert!(args["note"].as_str().unwrap_or("").contains("lineA\nlineB"), "newline corrupted: {args}");

    // 2. Anthropic tool_choice: {"type": "any"} violation (plain text) -> sync 502 + SSE error
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "I refuse to call tools.".to_string(),
        thought: String::new(),
    });
    let ant_any_sync = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 512,
                "tools": ant_tools,
                "tool_choice": {"type": "any"},
                "messages": [{"role": "user", "content": "Must call any tool"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ant_any_sync.status, 502, "Anthropic any violation sync should 502, got {}: {}", ant_any_sync.status, ant_any_sync.body);

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "I refuse to call tools in SSE.".to_string(),
        thought: String::new(),
    });
    let ant_any_sse = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 512,
                "stream": true,
                "tools": ant_tools,
                "tool_choice": {"type": "any"},
                "messages": [{"role": "user", "content": "Must call any tool SSE"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert!(
        ant_any_sse.status >= 400 || ant_any_sse.body.contains("error"),
        "Anthropic any violation SSE must error, got status={} body={}",
        ant_any_sse.status,
        ant_any_sse.body
    );
    assert!(
        !ant_any_sse.body.contains("I refuse to call tools in SSE."),
        "Anthropic any violation SSE leaked prose: {}",
        ant_any_sse.body
    );

    // 3. Anthropic tool_choice: {"type": "tool", "name": "fetch_doc"} violation (model calls list_dir)
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "```tool_calls\n{\"tool_calls\":[{\"name\":\"list_dir\",\"arguments\":{\"dir\":\"src\"}}]}\n```".to_string(),
        thought: String::new(),
    });
    let ant_wrong_tool = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 512,
                "tools": ant_tools,
                "tool_choice": {"type": "tool", "name": "fetch_doc"},
                "messages": [{"role": "user", "content": "Must call fetch_doc"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ant_wrong_tool.status, 502, "Anthropic specific tool mismatch must 502, got {}: {}", ant_wrong_tool.status, ant_wrong_tool.body);

    // 4. Anthropic specific tool + disable_parallel_tool_use: true with 2 distinct calls to same tool -> truncated to 1
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "```tool_calls\n{\"tool_calls\":[{\"name\":\"fetch_doc\",\"arguments\":{\"url\":\"https://a.test\"}},{\"name\":\"fetch_doc\",\"arguments\":{\"url\":\"https://b.test\"}}]}\n```".to_string(),
        thought: String::new(),
    });
    let ant_single = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 512,
                "tools": ant_tools,
                "tool_choice": {"type": "tool", "name": "fetch_doc", "disable_parallel_tool_use": true},
                "messages": [{"role": "user", "content": "Call fetch_doc once"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ant_single.status, 200, "body={}", ant_single.body);
    let j_single: Value = serde_json::from_str(&ant_single.body).unwrap();
    let tu_single: Vec<&Value> = j_single["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .collect();
    assert_eq!(tu_single.len(), 1, "disable_parallel_tool_use must limit 2 same-tool calls to 1: {j_single}");

    // 5. OpenAI tool_choice: "none" in SSE stream must NOT emit tool_calls
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "```tool_calls\n{\"tool_calls\":[{\"name\":\"list_dir\",\"arguments\":{\"dir\":\"src\"}}]}\n```".to_string(),
        thought: String::new(),
    });
    let oa_none_sse = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "stream": true,
                "tools": oa_tools,
                "tool_choice": "none",
                "messages": [{"role": "user", "content": "Do not call tool in SSE"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(oa_none_sse.status, 200);
    assert!(!oa_none_sse.body.contains("\"finish_reason\":\"tool_calls\""), "OpenAI none SSE emitted tool_calls finish_reason: {}", oa_none_sse.body);
    assert!(!oa_none_sse.body.contains("\"delta\":{\"tool_calls\""), "OpenAI none SSE emitted delta.tool_calls: {}", oa_none_sse.body);

    // 6. Opt-in thoughts + tool_calls together in sync & SSE (OpenAI & Anthropic)
    let combo_thought = "Need to inspect directory before answering.".to_string();
    let combo_text = "```tool_calls\n{\"tool_calls\":[{\"name\":\"list_dir\",\"arguments\":{\"dir\":\"docs\"}}]}\n```".to_string();

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: combo_text.clone(),
        thought: combo_thought.clone(),
    });
    let oa_combo_sync = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "include_thoughts": true,
                "tools": oa_tools,
                "messages": [{"role": "user", "content": "Think and list docs"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(oa_combo_sync.status, 200);
    let j_ocs: Value = serde_json::from_str(&oa_combo_sync.body).unwrap();
    assert_eq!(j_ocs["choices"][0]["finish_reason"].as_str(), Some("tool_calls"));
    assert!(j_ocs["choices"][0]["message"]["reasoning_content"].as_str().unwrap_or("").contains("Need to inspect directory"));
    assert_eq!(j_ocs["choices"][0]["message"]["tool_calls"][0]["function"]["name"].as_str(), Some("list_dir"));

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: combo_text.clone(),
        thought: combo_thought.clone(),
    });
    let ant_combo_sse = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 1024,
                "stream": true,
                "thinking": {"type": "enabled", "budget_tokens": 2048},
                "tools": ant_tools,
                "messages": [{"role": "user", "content": "Think and list docs SSE"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ant_combo_sse.status, 200);
    assert!(ant_combo_sse.body.contains("thinking_delta") && ant_combo_sse.body.contains("Need to inspect directory"));
    assert!(ant_combo_sse.body.contains("tool_use") && ant_combo_sse.body.contains("list_dir"));
}

#[tokio::test]
async fn p1_r2_review_fixes_e2e_regression() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 1).await;

    // --- R2-P1.2: Cross-origin /health returns ONLY public liveness fields (no stats/paths/accounts) ---
    let health = raw_http(
        server.port,
        "GET",
        "/health",
        &[("Origin", "https://evil.example")],
        None,
    )
    .await
    .unwrap();
    assert_eq!(health.status, 200);
    assert_cors_headers(&health, "R2-P1.2 GET /health");
    let hv: Value = serde_json::from_str(&health.body).unwrap();
    assert_eq!(hv["status"], json!("ok"));
    assert!(hv.get("ts").is_some());
    assert!(hv.get("stats").is_none(), "/health leaked stats: {}", health.body);
    assert!(hv.get("pi_integration").is_none(), "/health leaked pi_integration: {}", health.body);
    assert!(hv.get("magpie_usage").is_none(), "/health leaked magpie_usage: {}", health.body);
    assert!(hv.get("models").is_none(), "/health leaked models: {}", health.body);

    // --- R2-P1.3: tool_choice=required (OpenAI) & type=any (Anthropic) reject undeclared tools (sync + SSE) ---
    let oa_tools = json!([
        {"type": "function", "function": {"name": "bash", "description": "Shell", "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}}},
        {"type": "function", "function": {"name": "read", "description": "Read", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}}
    ]);
    let ant_tools = json!([
        {"name": "bash", "description": "Shell", "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}}},
        {"name": "read", "description": "Read", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}}
    ]);
    let ghost_reply = "```json\n{\"tool_calls\":[{\"name\":\"undeclared_ghost_tool\",\"arguments\":{\"x\":1}}]}\n```";

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: ghost_reply.into(),
        thought: String::new(),
    });
    let oa_req_sync = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "tools": oa_tools,
                "tool_choice": "required",
                "messages": [{"role": "user", "content": "Call a declared tool"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(oa_req_sync.status, 502, "OpenAI required must reject undeclared tool: {}", oa_req_sync.body);
    assert!(!oa_req_sync.body.contains("undeclared_ghost_tool"));

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: ghost_reply.into(),
        thought: String::new(),
    });
    let oa_req_sse = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "stream": true,
                "tools": oa_tools,
                "tool_choice": "required",
                "messages": [{"role": "user", "content": "Call a declared tool SSE"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert!(
        oa_req_sse.status >= 400 || oa_req_sse.body.contains("\"error\""),
        "OpenAI SSE required must error on undeclared tool: status={} body={}",
        oa_req_sse.status,
        oa_req_sse.body
    );
    assert!(!oa_req_sse.body.contains("undeclared_ghost_tool"));

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: ghost_reply.into(),
        thought: String::new(),
    });
    let ant_any_sync = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 512,
                "tools": ant_tools,
                "tool_choice": {"type": "any"},
                "messages": [{"role": "user", "content": "Call a declared tool"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ant_any_sync.status, 502, "Anthropic any must reject undeclared tool: {}", ant_any_sync.body);
    assert!(!ant_any_sync.body.contains("undeclared_ghost_tool"));

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: ghost_reply.into(),
        thought: String::new(),
    });
    let ant_any_sse = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 512,
                "stream": true,
                "tools": ant_tools,
                "tool_choice": {"type": "any"},
                "messages": [{"role": "user", "content": "Call a declared tool SSE"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert!(
        ant_any_sse.status >= 400 || ant_any_sse.body.contains("\"error\""),
        "Anthropic SSE any must error on undeclared tool: status={} body={}",
        ant_any_sse.status,
        ant_any_sse.body
    );
    assert!(!ant_any_sse.body.contains("undeclared_ghost_tool"));

    // --- R2-P1.1(A): Session A pinned -> Session B switches tab & cancels -> Session A must NOT blindly hit stale slot ---
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "Session A turn 1 ok".into(),
        thought: String::new(),
    });
    let sess_a_t1 = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "session_id": "sess-r2-A",
                "messages": [{"role": "user", "content": "Hello from A turn 1"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(sess_a_t1.status, 200);

    // Now Session B reuses the idle tab and client disconnects during slow submit_prompt (tests BOTH stale session clear AND <=2s slow-submit stop!)
    let stop_before = state.lock().unwrap().stop_clicked_count;
    {
        let mut g = state.lock().unwrap();
        g.slow_submit_delay_ms = 2600;
        g.navigated_urls.clear();
        g.set_mode(MockTurnMode::HangBeforeFirstToken);
    }
    let sess_b_req = json!({
        "model": "gemini-4-neon",
        "stream": true,
        "session_id": "sess-r2-B",
        "messages": [{"role": "user", "content": "Slow submit from B"}]
    })
    .to_string();
    let s_b = open_sse_stream(server.port, "/v1/chat/completions", &sess_b_req)
        .await
        .unwrap();
    let wait_active = Instant::now();
    while wait_active.elapsed() < Duration::from_secs(5) {
        if get_stats(server.port).await["active_slots"].as_u64() == Some(1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(get_stats(server.port).await["active_slots"].as_u64(), Some(1));

    // Disconnect Session B mid-submit_prompt and measure total time to stop + slot release
    let disc_t = Instant::now();
    drop(s_b);
    let mut done_ms = None;
    while disc_t.elapsed() < Duration::from_millis(2500) {
        let st = get_stats(server.port).await;
        let stopped_or_closed = {
            let g = state.lock().unwrap();
            g.stop_clicked_count > stop_before || g.closed_targets > 0
        };
        if st["active_slots"].as_u64() == Some(0) && stopped_or_closed {
            done_ms = Some(disc_t.elapsed().as_millis());
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let elapsed_stop = done_ms.expect("R2-P1.1: slow submit cancel must stop/close AND free slot within 2s");
    assert!(
        elapsed_stop <= 2000,
        "R2-P1.1: slow submit cancel took {}ms (> 2000ms SLA)",
        elapsed_stop
    );

    // Restore fast submit; Session A turn 2 must NOT falsely hit a stale slot without navigating back to its saved chat URL
    {
        let mut g = state.lock().unwrap();
        g.slow_submit_delay_ms = 0;
        g.navigated_urls.clear();
        g.set_mode(MockTurnMode::Instant {
            text: "Session A turn 2 ok".into(),
            thought: String::new(),
        });
    }
    let sess_a_t2 = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "session_id": "sess-r2-A",
                "messages": [
                    {"role": "user", "content": "Hello from A turn 1"},
                    {"role": "assistant", "content": "Session A turn 1 ok"},
                    {"role": "user", "content": "Follow-up for A turn 2"}
                ]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(sess_a_t2.status, 200);
    // Because Session A's tab binding was detached when Session B reused it, Session A must navigate back to its saved chat URL
    assert!(
        state
            .lock()
            .unwrap()
            .navigated_urls
            .iter()
            .any(|u| u.contains("/app/mock-conv-1")),
        "Session A turn 2 must navigate back to its saved chat URL instead of reusing detached slot blindly; navigated={:?}",
        state.lock().unwrap().navigated_urls
    );
}

#[tokio::test]
async fn tt143_ac1_parallel_tool_calls_special_chars_and_sse_history_fidelity() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "ALL_THREE_PARALLEL_TOOLS_SEEN".to_string(),
        thought: String::new(),
    });
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 2).await;

    let payload = json!({
        "model": "gemini-4-neon",
        "stream": true,
        "messages": [
            {"role": "user", "content": "Run 3 parallel tools and inspect special chars."},
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [
                    {
                        "id": "call_par_1",
                        "type": "function",
                        "function": {
                            "name": "search_files",
                            "arguments": "{\"pattern\":\"C:\\\\Users\\\\test\\nline2\",\"emoji\":\"🚀\"}"
                        }
                    },
                    {
                        "id": "call_par_2",
                        "type": "function",
                        "function": {
                            "name": "read_chunk",
                            "arguments": "{\"path\":\"src/lib.rs\",\"offset\":10}"
                        }
                    },
                    {
                        "id": "call_par_3",
                        "type": "function",
                        "function": {
                            "name": "ping_empty",
                            "arguments": ""
                        }
                    }
                ]
            },
            {"role": "tool", "tool_call_id": "call_par_1", "name": "search_files", "content": "MATCH_PAR_1"},
            {"role": "tool", "tool_call_id": "call_par_2", "name": "read_chunk", "content": "MATCH_PAR_2"},
            {"role": "tool", "tool_call_id": "call_par_3", "name": "ping_empty", "content": "MATCH_PAR_3"},
            {"role": "user", "content": "Summarize all 3 parallel results."}
        ]
    })
    .to_string();

    let resp = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(&payload),
    )
    .await
    .expect("POST parallel tool_calls SSE");
    assert_eq!(resp.status, 200, "status={}, body={}", resp.status, resp.body);
    assert!(resp.body.contains("ALL_THREE_PARALLEL_TOOLS_SEEN"));

    let prompt = state
        .lock()
        .unwrap()
        .captured_prompts
        .last()
        .cloned()
        .expect("captured prompt");
    for needle in [
        "call_par_1",
        "call_par_2",
        "call_par_3",
        "search_files",
        "read_chunk",
        "ping_empty",
        "🚀",
        "src/lib.rs",
        "MATCH_PAR_1",
        "MATCH_PAR_2",
        "MATCH_PAR_3",
    ] {
        assert!(
            prompt.contains(needle),
            "parallel tool_calls SSE history lost `{needle}` in prompt:\n{prompt}"
        );
    }
}

#[tokio::test]
async fn tt143_ac2_multi_queued_cancel_and_survivor_handoff_within_2s() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 1).await;

    // 1. Holder occupies the only slot in slow-stream mode (mid-stream).
    state.lock().unwrap().set_mode(MockTurnMode::SlowStream {
        partial_text: "PARTIAL_ANTHROPIC_CHUNK ".to_string(),
        thought: String::new(),
    });
    let holder_body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 512,
        "stream": true,
        "messages": [{"role": "user", "content": "Holder anthropic mid-stream"}]
    })
    .to_string();
    let mut s_holder = open_sse_stream(server.port, "/v1/messages", &holder_body)
        .await
        .expect("open anthropic holder");

    // Read until at least one partial chunk arrives on the wire.
    let mut buf = [0u8; 4096];
    let mut received = String::new();
    let read_start = Instant::now();
    while read_start.elapsed() < Duration::from_secs(5) {
        if let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(200), s_holder.read(&mut buf)).await
        {
            if n == 0 {
                break;
            }
            received.push_str(&String::from_utf8_lossy(&buf[..n]));
            if received.contains("PARTIAL_ANTHROPIC_CHUNK") {
                break;
            }
        }
    }
    assert!(
        received.contains("PARTIAL_ANTHROPIC_CHUNK"),
        "expected partial Anthropic chunk before queueing, got: {received}"
    );

    // 2. Enqueue 2 distinct requests while slot is busy (queued == 2).
    let q1_body = json!({
        "model": "gemini-4-neon",
        "stream": true,
        "messages": [{"role": "user", "content": "Queued survivor request 1"}]
    })
    .to_string();
    let q2_body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 256,
        "stream": true,
        "messages": [{"role": "user", "content": "Queued victim request 2"}]
    })
    .to_string();
    let mut s_q1 = open_sse_stream(server.port, "/v1/chat/completions", &q1_body)
        .await
        .expect("open queued survivor");
    let s_q2 = open_sse_stream(server.port, "/v1/messages", &q2_body)
        .await
        .expect("open queued victim");

    let wait_q2 = Instant::now();
    while wait_q2.elapsed() < Duration::from_secs(5) {
        if get_stats(server.port).await["queued"].as_u64() == Some(2) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(get_stats(server.port).await["queued"].as_u64(), Some(2));

    // 3. Cancel queued victim q2 -> queued must drop from 2 to 1 within 2s without error/cooldown.
    let t_q2 = Instant::now();
    drop(s_q2);
    let mut q2_ms = None;
    while t_q2.elapsed() < Duration::from_millis(2500) {
        let st = get_stats(server.port).await;
        if st["queued"].as_u64() == Some(1) {
            q2_ms = Some(t_q2.elapsed().as_millis());
            assert_eq!(st["total_errors"].as_u64(), Some(0));
            assert_eq!(st["cooldown_remaining_ms"].as_u64(), Some(0));
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        q2_ms.expect("q2 disconnect did not decrement queued") <= 2000,
        "q2 disconnect exceeded 2s"
    );

    // 4. Switch mock to Instant for survivor q1, then disconnect mid-stream Anthropic holder.
    let stop_before = state.lock().unwrap().stop_clicked_count;
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "SURVIVOR_Q1_COMPLETED_OK".to_string(),
        thought: String::new(),
    });
    let t_hold = Instant::now();
    drop(s_holder);

    // Survivor q1 should receive its full SSE response and slot/queue return to 0 cleanly.
    let mut q1_resp = String::new();
    let mut q1_buf = [0u8; 4096];
    let q1_deadline = Instant::now();
    while q1_deadline.elapsed() < Duration::from_secs(6) {
        match tokio::time::timeout(Duration::from_millis(300), s_q1.read(&mut q1_buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                q1_resp.push_str(&String::from_utf8_lossy(&q1_buf[..n]));
                if q1_resp.contains("[DONE]") {
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(
        q1_resp.contains("SURVIVOR_Q1_COMPLETED_OK"),
        "survivor q1 failed to complete after holder cancel: {q1_resp}"
    );
    assert!(
        t_hold.elapsed() <= Duration::from_secs(4),
        "holder stop + survivor handoff took too long: {:?}",
        t_hold.elapsed()
    );
    assert!(
        state.lock().unwrap().stop_clicked_count > stop_before,
        "Anthropic mid-stream disconnect must trigger webpage Stop"
    );

    let final_st = get_stats(server.port).await;
    assert_eq!(final_st["active_slots"].as_u64(), Some(0));
    assert_eq!(final_st["queued"].as_u64(), Some(0));
    assert_eq!(final_st["total_errors"].as_u64(), Some(0));
    assert_eq!(final_st["cooldown_remaining_ms"].as_u64(), Some(0));
}

#[tokio::test]
async fn tt143_ac3_count_tokens_rich_blocks_and_apikey_preflight_cors() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(Some("tt143-secret-key"), cdp_port, 2).await;

    // 1. With --api-key enabled, unauthenticated OPTIONS preflight must still return 204 + CORS.
    for path in [
        "/v1/messages/count_tokens",
        "/messages/count_tokens",
        "/v1/chat/completions",
        "/v1/messages",
    ] {
        let pre = raw_http(
            server.port,
            "OPTIONS",
            path,
            &[
                ("Origin", "https://web-sdk.example"),
                ("Access-Control-Request-Method", "POST"),
                ("Access-Control-Request-Headers", "content-type,x-api-key,authorization"),
            ],
            None,
        )
        .await
        .unwrap();
        assert_eq!(pre.status, 204, "OPTIONS {path} with api-key must return 204, got {}", pre.status);
        assert_cors_headers(&pre, &format!("api-key OPTIONS {path}"));
    }

    // 2. Unauthenticated POST to count_tokens returns 401 WITH CORS headers.
    for path in ["/v1/messages/count_tokens", "/messages/count_tokens"] {
        let unauth = raw_http(
            server.port,
            "POST",
            path,
            &[
                ("Content-Type", "application/json"),
                ("Origin", "https://web-sdk.example"),
            ],
            Some(&json!({"model": "claude-sonnet-4-5", "messages": [{"role": "user", "content": "hi"}]}).to_string()),
        )
        .await
        .unwrap();
        assert_eq!(unauth.status, 401, "expected 401 on {path}, got {}", unauth.status);
        assert_cors_headers(&unauth, &format!("401 {path}"));
    }

    // 3. Rich Anthropic payload (system block array + tool_use + tool_result + tools + thinking)
    let rich_payload = json!({
        "model": "claude-sonnet-4-5",
        "system": [
            {"type": "text", "text": "You are an expert code auditor."},
            {"type": "text", "text": "Always inspect tool outputs carefully."}
        ],
        "thinking": {"type": "enabled", "budget_tokens": 1024},
        "tools": [{
            "name": "inspect_file",
            "description": "Inspect a file by path",
            "input_schema": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }
        }],
        "messages": [
            {"role": "user", "content": "Check Cargo.toml"},
            {
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Inspecting Cargo.toml."},
                    {"type": "tool_use", "id": "toolu_01", "name": "inspect_file", "input": {"path": "Cargo.toml"}}
                ]
            },
            {
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_01", "content": "[package]\nname = \"gemini-bridge\"\nversion = \"0.2.3\""}
                ]
            }
        ]
    })
    .to_string();

    let ok_xkey = raw_http(
        server.port,
        "POST",
        "/v1/messages/count_tokens",
        &[
            ("Content-Type", "application/json"),
            ("Origin", "https://web-sdk.example"),
            ("x-api-key", "tt143-secret-key"),
        ],
        Some(&rich_payload),
    )
    .await
    .unwrap();
    assert_eq!(ok_xkey.status, 200, "rich count_tokens failed: {}", ok_xkey.body);
    assert_cors_headers(&ok_xkey, "rich count_tokens x-api-key");
    let v_rich: Value = serde_json::from_str(&ok_xkey.body).unwrap();
    let rich_tokens = v_rich["input_tokens"].as_u64().expect("input_tokens u64");
    assert!(rich_tokens > 20, "expected rich payload tokens > 20, got {rich_tokens}");

    // 4. Bearer auth on alias /messages/count_tokens produces identical count.
    let ok_bearer = raw_http(
        server.port,
        "POST",
        "/messages/count_tokens",
        &[
            ("Content-Type", "application/json"),
            ("Origin", "https://web-sdk.example"),
            ("Authorization", "Bearer tt143-secret-key"),
        ],
        Some(&rich_payload),
    )
    .await
    .unwrap();
    assert_eq!(ok_bearer.status, 200, "alias bearer count_tokens failed: {}", ok_bearer.body);
    assert_cors_headers(&ok_bearer, "alias bearer count_tokens");
    assert_eq!(
        serde_json::from_str::<Value>(&ok_bearer.body).unwrap()["input_tokens"].as_u64(),
        Some(rich_tokens)
    );
}

#[tokio::test]
async fn tt143_ac4_combined_tolerant_json_dedup_strict_tool_choice_and_empty_thoughts() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 2).await;

    let oa_tools = json!([
        {"type": "function", "function": {"name": "read", "description": "Read", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}},
        {"type": "function", "function": {"name": "bash", "description": "Shell", "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}}}
    ]);
    let ant_tools = json!([
        {"name": "read", "description": "Read", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}},
        {"name": "bash", "description": "Shell", "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}}}
    ]);

    // 1. Combined tolerant JSON stress: unclosed fence + /* block comment */ + // line comment +
    //    trailing commas + raw newline inside string + nested OpenAI `function` object + duplicate call dedup (7e8b257).
    let nasty_reply = "```tool_calls\n{\n  /* block comment */\n  \"tool_calls\": [\n    // duplicate call 1\n    {\n      \"type\": \"function\",\n      \"function\": {\n        \"name\": \"bash\",\n        \"arguments\": \"{\\\"command\\\": \\\"echo hello\nworld\\\"}\",\n      },\n    },\n    {\n      \"type\": \"function\",\n      \"function\": {\n        \"name\": \"bash\",\n        \"arguments\": \"{\\\"command\\\": \\\"echo hello\nworld\\\"}\",\n      },\n    },\n  ],\n}";
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: nasty_reply.to_string(),
        thought: String::new(),
    });
    let r_nasty = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "tools": oa_tools,
                "messages": [{"role": "user", "content": "Run nasty tolerant json"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r_nasty.status, 200, "nasty tolerant json failed: {}", r_nasty.body);
    let j_nasty: Value = serde_json::from_str(&r_nasty.body).unwrap();
    assert_eq!(j_nasty["choices"][0]["finish_reason"].as_str(), Some("tool_calls"));
    let tcs = j_nasty["choices"][0]["message"]["tool_calls"].as_array().unwrap();
    assert_eq!(tcs.len(), 1, "7e8b257 duplicate dedup should collapse identical calls to 1: {j_nasty}");
    assert_eq!(tcs[0]["function"]["name"].as_str(), Some("bash"));
    let parsed_args: Value = serde_json::from_str(tcs[0]["function"]["arguments"].as_str().unwrap()).unwrap();
    assert!(
        parsed_args["command"].as_str().unwrap_or("").contains("echo hello\nworld"),
        "raw newline inside nested function.arguments lost: {parsed_args}"
    );

    // 2. OpenAI required + parallel_tool_calls: false with 2 distinct valid tools -> truncated to 1 (sync + SSE)
    let two_tools_reply = "```tool_calls\n{\"tool_calls\":[{\"name\":\"read\",\"arguments\":{\"path\":\"a.rs\"}},{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}]}\n```";
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: two_tools_reply.to_string(),
        thought: String::new(),
    });
    let r_no_par_sync = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "tools": oa_tools,
                "tool_choice": "required",
                "parallel_tool_calls": false,
                "messages": [{"role": "user", "content": "Call at most one tool"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r_no_par_sync.status, 200, "body={}", r_no_par_sync.body);
    let j_np: Value = serde_json::from_str(&r_no_par_sync.body).unwrap();
    assert_eq!(
        j_np["choices"][0]["message"]["tool_calls"].as_array().unwrap().len(),
        1,
        "parallel_tool_calls=false must truncate 2 calls to 1: {j_np}"
    );

    // 3. Anthropic tool_choice: {"type": "none"} suppresses tool_use in both sync and SSE.
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: two_tools_reply.to_string(),
        thought: String::new(),
    });
    let r_ant_none_sync = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 512,
                "tools": ant_tools,
                "tool_choice": {"type": "none"},
                "messages": [{"role": "user", "content": "No tool use allowed"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r_ant_none_sync.status, 200, "body={}", r_ant_none_sync.body);
    let j_an: Value = serde_json::from_str(&r_ant_none_sync.body).unwrap();
    assert_ne!(j_an["stop_reason"].as_str(), Some("tool_use"));
    assert!(
        !j_an["content"].as_array().unwrap().iter().any(|b| b["type"] == "tool_use"),
        "Anthropic tool_choice=none must not emit tool_use: {j_an}"
    );

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: two_tools_reply.to_string(),
        thought: String::new(),
    });
    let r_ant_none_sse = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 512,
                "stream": true,
                "tools": ant_tools,
                "tool_choice": {"type": "none"},
                "messages": [{"role": "user", "content": "No tool use allowed SSE"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r_ant_none_sse.status, 200);
    assert!(!r_ant_none_sse.body.contains("\"type\":\"tool_use\""), "Anthropic SSE none emitted tool_use: {}", r_ant_none_sse.body);

    // 4. Opt-in thoughts when webpage returns NO thoughts (empty thought) -> clean response, no empty thinking block.
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "DIRECT_ANSWER_NO_THOUGHT".to_string(),
        thought: String::new(),
    });
    let r_empty_th = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 256,
                "thinking": {"type": "enabled", "budget_tokens": 1024},
                "messages": [{"role": "user", "content": "Answer directly"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r_empty_th.status, 200, "body={}", r_empty_th.body);
    let j_et: Value = serde_json::from_str(&r_empty_th.body).unwrap();
    assert!(
        !j_et["content"].as_array().unwrap().iter().any(|b| b["type"] == "thinking"),
        "empty thought should not produce an empty thinking block: {j_et}"
    );
    assert_eq!(j_et["content"][0]["text"].as_str(), Some("DIRECT_ANSWER_NO_THOUGHT"));
}

async fn spawn_bridge_multi_account_with_tmp(
    cdp_port: u16,
    accounts_csv: &str,
    max_concurrency: usize,
    max_idle_tabs: usize,
    isolated_tmp: &std::path::Path,
) -> ServerGuard {
    let port = pick_free_port();
    let bin = env!("CARGO_BIN_EXE_gemini-bridge");
    let accounts_file = isolated_tmp.join("accounts.json");
    let mut cmd = Command::new(bin);
    cmd.arg("serve")
        .arg("--port")
        .arg(port.to_string())
        .arg("--cdp-port")
        .arg(cdp_port.to_string())
        .arg("--headless")
        .arg("--accounts")
        .arg(accounts_csv)
        .arg("--permission-mode")
        .arg("bypass")
        .arg("--no-magpie-usage")
        .arg("--min-interval-ms")
        .arg("0")
        .arg("--max-concurrency")
        .arg(max_concurrency.to_string())
        .arg("--max-idle-tabs")
        .arg(max_idle_tabs.to_string())
        .env("GEMINI_BRIDGE_ACCOUNTS_PATH", &accounts_file)
        .env("TMP", isolated_tmp)
        .env("TEMP", isolated_tmp)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = cmd.spawn().expect("spawn multi-account gemini-bridge serve");
    let guard = ServerGuard {
        child,
        port,
        cleanup_paths: vec![isolated_tmp.to_path_buf()],
    };

    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Ok(resp) = raw_http(port, "GET", "/api/status", &[], None).await {
            if resp.status > 0 {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "multi-account gemini-bridge did not become ready on port {}",
            port
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    guard
}

#[tokio::test]
async fn p1_r3_cross_account_nav_cancel_and_long_prompt_temp_file_cleanup_e2e() {
    let isolated_tmp = std::env::temp_dir().join(format!(
        "gb_r3_e2e_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&isolated_tmp).expect("create isolated tmp dir");

    let state = Arc::new(Mutex::new(MockCdpState {
        current_page_url: "https://gemini.google.com/u/0/app".to_string(),
        ..MockCdpState::default()
    }));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    // max_concurrency=1 & max_idle_tabs=1 forces max_tabs=1 so Account B (u1) must take over
    // Account A's (u0) single tab slot via ReuseIdleOtherAccount.
    let server =
        spawn_bridge_multi_account_with_tmp(cdp_port, "0,1", 1, 1, &isolated_tmp).await;

    // --- R3-P1.1: Two distinct accounts (u0 and u1) at max_tabs=1 ---
    // 1. Account A (u0) completes Turn 1, owning the single managed tab slot.
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "Account u0 turn 1 ok".into(),
        thought: String::new(),
    });
    let u0_t1 = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "account_id": "u0",
                "messages": [{"role": "user", "content": "ACCOUNT_U0_TURN_1"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(u0_t1.status, 200, "u0 turn 1 failed: {}", u0_t1.body);

    // 2. Account B (u1) starts streaming request, taking over u0's idle slot and navigating to /u/1/app.
    //    As soon as Page.navigate(/u/1/app) executes (during the 450ms settle window), client disconnects!
    {
        let mut g = state.lock().unwrap();
        g.navigated_urls.clear();
        g.captured_submissions.clear();
        g.set_mode(MockTurnMode::HangBeforeFirstToken);
    }
    let u1_cancel_body = json!({
        "model": "gemini-4-neon",
        "account_id": "u1",
        "stream": true,
        "messages": [{"role": "user", "content": "ACCOUNT_U1_CANCELLED_MID_NAV"}]
    })
    .to_string();
    let u1_stream = open_sse_stream(server.port, "/v1/chat/completions", &u1_cancel_body)
        .await
        .unwrap();

    // Wait until Mock CDP records Page.navigate to Account B (/u/1/app)
    let wait_nav = Instant::now();
    let mut saw_u1_nav = false;
    while wait_nav.elapsed() < Duration::from_secs(8) {
        if state
            .lock()
            .unwrap()
            .navigated_urls
            .iter()
            .any(|u| u.contains("/u/1/app"))
        {
            saw_u1_nav = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        saw_u1_nav,
        "Expected Account B (u1) to navigate the reused tab to /u/1/app; navigated={:?}",
        state.lock().unwrap().navigated_urls
    );

    // Disconnect immediately during the post-navigate 450ms window (while the page is physically on /u/1/app!)
    let cancel_t = Instant::now();
    drop(u1_stream);
    let mut released_ms = None;
    while cancel_t.elapsed() < Duration::from_millis(2500) {
        if get_stats(server.port).await["active_slots"].as_u64() == Some(0) {
            released_ms = Some(cancel_t.elapsed().as_millis());
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let released_ms = released_ms.expect("Cross-account cancel must release slot promptly");
    assert!(
        released_ms <= 2000,
        "Cross-account cancel took {}ms (> 2000ms)",
        released_ms
    );
    assert!(
        state.lock().unwrap().current_page_url.contains("/u/1/app"),
        "Mock tab should currently be sitting on /u/1/app after cancelled switch"
    );

    // 3. Now Account A (u0) sends a brand-new chat.
    //    If stale account_id="u0" remained, u0 would hit ReuseIdleSameAccount, see 0 responses on
    //    /u/1/app, skip navigation, and submit u0's prompt into Account B's (/u/1/app) page!
    //    With our fix, slot account_id was cleared to empty, forcing u0 to navigate back to /u/0/app.
    {
        let mut g = state.lock().unwrap();
        g.navigated_urls.clear();
        g.captured_submissions.clear();
        g.set_mode(MockTurnMode::Instant {
            text: "Account u0 turn 2 safe".into(),
            thought: String::new(),
        });
    }
    let u0_t2 = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "account_id": "u0",
                "messages": [{"role": "user", "content": "ACCOUNT_U0_MUST_LAND_ON_U0"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(u0_t2.status, 200, "u0 turn 2 failed: {}", u0_t2.body);
    {
        let g = state.lock().unwrap();
        assert!(
            g.navigated_urls.iter().any(|u| u.contains("/u/0/app")),
            "R3-P1.1: u0 must explicitly navigate back to /u/0/app after cancelled u1 switch; navigated={:?}",
            g.navigated_urls
        );
        let (submitted_url, submitted_text) = g
            .captured_submissions
            .last()
            .expect("expected u0 submission to be recorded");
        assert!(
            submitted_url.contains("/u/0/app") && !submitted_url.contains("/u/1/app"),
            "R3-P1.1: u0 prompt landed on wrong account page {:?}!",
            submitted_url
        );
        assert!(
            submitted_text.contains("ACCOUNT_U0_MUST_LAND_ON_U0"),
            "Expected u0 prompt text, got {:?}",
            submitted_text
        );
    }

    // --- R3-P1.2: Long prompt (> 24,000 bytes default threshold) cancelled during submit_prompt ---
    // Must stop/close tab within <=2s AND delete the plaintext gemini_prompt_*.txt temp file.
    let stop_before = state.lock().unwrap().stop_clicked_count;
    let closed_before = state.lock().unwrap().closed_targets;
    {
        let mut g = state.lock().unwrap();
        g.uploaded_files.clear();
        g.uploaded_file_existed_at_upload.clear();
        g.slow_file_preview_delay_ms = 2600;
        g.slow_submit_delay_ms = 2600;
        g.set_mode(MockTurnMode::HangBeforeFirstToken);
    }
    let long_prompt = format!("SENSITIVE_LONG_PROMPT_START {}", "ABCDEFGH_0123456789_".repeat(1300));
    assert!(long_prompt.len() > 24_000);
    let long_body = json!({
        "model": "gemini-4-neon",
        "account_id": "u0",
        "stream": true,
        "messages": [{"role": "user", "content": long_prompt}]
    })
    .to_string();
    let long_stream = open_sse_stream(server.port, "/v1/chat/completions", &long_body)
        .await
        .unwrap();

    // Wait until DOM.setFileInputFiles is called (proving the temp .txt file was written & attached
    // and submit_prompt is now suspended in the file-preview wait).
    let wait_upload = Instant::now();
    let mut uploaded_path = None;
    while wait_upload.elapsed() < Duration::from_secs(8) {
        let g = state.lock().unwrap();
        if let Some(p) = g.uploaded_files.first() {
            assert_eq!(
                g.uploaded_file_existed_at_upload.first().copied(),
                Some(true),
                "Temp prompt file should exist on disk when DOM.setFileInputFiles runs"
            );
            uploaded_path = Some(p.clone());
            break;
        }
        drop(g);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let uploaded_path =
        uploaded_path.expect("Expected long prompt (>24KB) to trigger DOM.setFileInputFiles");

    // Disconnect client mid-submission while submit_prompt is suspended awaiting file-preview!
    let disc_t = Instant::now();
    drop(long_stream);
    let mut stop_done_ms = None;
    while disc_t.elapsed() < Duration::from_millis(2500) {
        let st = get_stats(server.port).await;
        let stopped_or_closed = {
            let g = state.lock().unwrap();
            g.stop_clicked_count > stop_before || g.closed_targets > closed_before
        };
        if st["active_slots"].as_u64() == Some(0) && stopped_or_closed {
            stop_done_ms = Some(disc_t.elapsed().as_millis());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let stop_done_ms =
        stop_done_ms.expect("R3-P1.2: long prompt cancel must stop/close tab and free slot <= 2s");
    assert!(
        stop_done_ms <= 2000,
        "R3-P1.2: long prompt cancel took {}ms (> 2000ms SLA)",
        stop_done_ms
    );

    // Verify the uploaded plaintext file is deleted AND zero gemini_prompt_*.txt files remain.
    assert!(
        !std::path::Path::new(&uploaded_path).exists(),
        "R3-P1.2: plaintext temp prompt file {:?} leaked on disk after submit cancellation!",
        uploaded_path
    );
    let leftover_prompt_files: Vec<String> = std::fs::read_dir(&isolated_tmp)
        .expect("read isolated tmp dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with("gemini_prompt_") && name.ends_with(".txt"))
        .collect();
    assert!(
        leftover_prompt_files.is_empty(),
        "R3-P1.2: leftover gemini_prompt_*.txt files in isolated tmp: {:?}",
        leftover_prompt_files
    );
}

#[tokio::test]
async fn tt150_ac1_cross_account_relay_preserves_tool_calls_and_nested_args() {
    let isolated_tmp = std::env::temp_dir().join(format!(
        "gb_tt150_ac1_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&isolated_tmp).expect("create isolated tmp dir");

    let state = Arc::new(Mutex::new(MockCdpState {
        current_page_url: "https://gemini.google.com/u/0/app".to_string(),
        ..MockCdpState::default()
    }));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server =
        spawn_bridge_multi_account_with_tmp(cdp_port, "0,1", 1, 1, &isolated_tmp).await;

    // Warm up account u0 first so u1 switch represents a cross-account cold-start rebuild
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "u0 warmup ok".into(),
        thought: String::new(),
    });
    let warm = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "account_id": "u0",
                "messages": [{"role": "user", "content": "WARMUP_U0"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(warm.status, 200, "u0 warmup failed: {}", warm.body);

    // Switch to account u1 with multi-turn OpenAI tool_calls (content: null + nested JSON args) & tool result
    {
        let mut g = state.lock().unwrap();
        g.captured_prompts.clear();
        g.captured_submissions.clear();
        g.set_mode(MockTurnMode::Instant {
            text: "RELAY_HISTORY_INTACT".into(),
            thought: String::new(),
        });
    }
    let nested_args = r#"{"path":"src/web/gateway.rs","filter":{"lines":[10,20],"regex":"tool_calls\\s*:"}}"#;
    let relay_body = json!({
        "model": "gemini-4-neon",
        "account_id": "u1",
        "messages": [
            {"role": "user", "content": "Check gateway tool_calls"},
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_tt150_nested_01",
                    "type": "function",
                    "function": {
                        "name": "inspect_ast",
                        "arguments": nested_args
                    }
                }]
            },
            {
                "role": "tool",
                "tool_call_id": "call_tt150_nested_01",
                "content": "{\"matches\":2,\"status\":\"ok\"}"
            },
            {"role": "user", "content": "Summarize the AST result"}
        ]
    })
    .to_string();

    let resp = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(&relay_body),
    )
    .await
    .unwrap();
    assert_eq!(resp.status, 200, "u1 relay failed: {}", resp.body);
    assert!(resp.body.contains("RELAY_HISTORY_INTACT"));

    let g = state.lock().unwrap();
    let (url, prompt) = g
        .captured_submissions
        .last()
        .expect("expected u1 submission");
    assert!(
        url.contains("/u/1/app"),
        "Expected submission on /u/1/app, got {}",
        url
    );
    assert!(
        prompt.contains("inspect_ast")
            && prompt.contains("call_tt150_nested_01")
            && prompt.contains("src/web/gateway.rs")
            && prompt.contains("\"lines\"")
            && prompt.contains("\"matches\":2"),
        "Cross-account rebuild dropped tool_calls metadata or nested args: {}",
        prompt
    );
}

#[tokio::test]
async fn tt150_ac2_anthropic_long_prompt_cancel_and_back_to_back_protocol_disconnects() {
    let isolated_tmp = std::env::temp_dir().join(format!(
        "gb_tt150_ac2_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&isolated_tmp).expect("create isolated tmp dir");

    let state = Arc::new(Mutex::new(MockCdpState {
        current_page_url: "https://gemini.google.com/u/0/app".to_string(),
        ..MockCdpState::default()
    }));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server =
        spawn_bridge_multi_account_with_tmp(cdp_port, "0", 1, 1, &isolated_tmp).await;

    // 1. Anthropic SSE long prompt (>24KB) cancelled during file-preview wait
    let err_before = get_stats(server.port).await["total_errors"].as_u64().unwrap_or(0);
    let stop_before = state.lock().unwrap().stop_clicked_count;
    let closed_before = state.lock().unwrap().closed_targets;
    {
        let mut g = state.lock().unwrap();
        g.uploaded_files.clear();
        g.uploaded_file_existed_at_upload.clear();
        g.slow_file_preview_delay_ms = 2600;
        g.slow_submit_delay_ms = 2600;
        g.set_mode(MockTurnMode::HangBeforeFirstToken);
    }
    let long_prompt = format!("ANTHROPIC_LONG_PROMPT_{}", "0123456789ABCDEF_".repeat(1600));
    assert!(long_prompt.len() > 24_000);
    let anth_long_body = json!({
        "model": "gemini-4-neon",
        "max_tokens": 256,
        "stream": true,
        "messages": [{"role": "user", "content": long_prompt}]
    })
    .to_string();
    let anth_stream = open_sse_stream(server.port, "/v1/messages", &anth_long_body)
        .await
        .unwrap();

    let wait_upload = Instant::now();
    let mut uploaded_path = None;
    while wait_upload.elapsed() < Duration::from_secs(8) {
        if let Some(p) = state.lock().unwrap().uploaded_files.first().cloned() {
            uploaded_path = Some(p);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let uploaded_path = uploaded_path.expect("Expected Anthropic long prompt to upload temp file");

    let disc_t = Instant::now();
    drop(anth_stream);
    let mut done_ms = None;
    let mut last_st = json!({});
    while disc_t.elapsed() < Duration::from_millis(2500) {
        let st = get_stats(server.port).await;
        last_st = st.clone();
        if st["active_slots"].as_u64() == Some(0) && st["queued"].as_u64() == Some(0) {
            done_ms = Some(disc_t.elapsed().as_millis());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let done_ms = done_ms.unwrap_or_else(|| {
        panic!(
            "Anthropic long prompt cancel must release slot <= 2s; st={}",
            last_st
        )
    });
    assert!(done_ms <= 2000, "Anthropic long prompt cancel took {}ms", done_ms);
    assert!(
        !std::path::Path::new(&uploaded_path).exists(),
        "Anthropic long prompt temp file leaked: {:?}",
        uploaded_path
    );
    let _ = (stop_before, closed_before);

    // 2. Back-to-back disconnects: OpenAI mid-stream -> Anthropic mid-stream -> healthy follow-up
    {
        let mut g = state.lock().unwrap();
        g.slow_file_preview_delay_ms = 0;
        g.slow_submit_delay_ms = 0;
    }
    for (label, path, body) in [
        (
            "OpenAI mid-stream",
            "/v1/chat/completions",
            json!({
                "model": "gemini-4-neon",
                "stream": true,
                "messages": [{"role": "user", "content": "BACK_TO_BACK_OAI"}]
            })
            .to_string(),
        ),
        (
            "Anthropic mid-stream",
            "/v1/messages",
            json!({
                "model": "gemini-4-neon",
                "max_tokens": 128,
                "stream": true,
                "messages": [{"role": "user", "content": "BACK_TO_BACK_ANTH"}]
            })
            .to_string(),
        ),
    ] {
        state.lock().unwrap().set_mode(MockTurnMode::SlowStream {
            partial_text: format!("streaming chunk for {}", label),
            thought: String::new(),
        });
        let prev_stops = state.lock().unwrap().stop_clicked_count;
        let mut stream = open_sse_stream(server.port, path, &body).await.unwrap();
        let mut buf = [0u8; 512];
        let _ = tokio::time::timeout(Duration::from_secs(6), stream.read(&mut buf)).await;

        let t0 = Instant::now();
        drop(stream);
        let mut released = None;
        while t0.elapsed() < Duration::from_millis(2500) {
            let st = get_stats(server.port).await;
            let stopped = state.lock().unwrap().stop_clicked_count > prev_stops;
            if st["active_slots"].as_u64() == Some(0)
                && st["queued"].as_u64() == Some(0)
                && stopped
            {
                released = Some(t0.elapsed().as_millis());
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let ms = released.unwrap_or_else(|| panic!("[{}] did not stop & release <= 2s", label));
        assert!(ms <= 2000, "[{}] cancel took {}ms (> 2000ms)", label, ms);
    }

    let st_after = get_stats(server.port).await;
    assert_eq!(st_after["active_slots"].as_u64(), Some(0));
    assert_eq!(st_after["queued"].as_u64(), Some(0));
    assert_eq!(
        st_after["total_errors"].as_u64().unwrap_or(0),
        err_before,
        "Client disconnects must not increment total_errors"
    );
    assert_eq!(
        st_after["cooldown_remaining_ms"].as_u64().unwrap_or(0),
        0,
        "Client disconnects must not trigger error cooldown"
    );

    // Follow-up normal request succeeds immediately
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "HEALTHY_AFTER_BACK_TO_BACK_CANCELS".into(),
        thought: String::new(),
    });
    let ok = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "messages": [{"role": "user", "content": "ping after cancels"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ok.status, 200, "Follow-up failed: {}", ok.body);
    assert!(ok.body.contains("HEALTHY_AFTER_BACK_TO_BACK_CANCELS"));
}

#[tokio::test]
async fn tt150_ac3_count_tokens_custom_preflight_headers_and_malformed_json_cors() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(Some("tt150-secret"), cdp_port, 1).await;

    for path in ["/v1/messages/count_tokens", "/messages/count_tokens"] {
        // 1. OPTIONS preflight with custom browser SDK headers returns 204 + CORS without auth
        let pre = raw_http(
            server.port,
            "OPTIONS",
            path,
            &[
                ("Origin", "https://app.example.com"),
                ("Access-Control-Request-Method", "POST"),
                (
                    "Access-Control-Request-Headers",
                    "authorization, x-api-key, anthropic-version, content-type",
                ),
            ],
            None,
        )
        .await
        .unwrap();
        assert_eq!(pre.status, 204, "OPTIONS {} expected 204, got {}", path, pre.status);
        assert_cors_headers(&pre, &format!("OPTIONS {}", path));

        // 2. Malformed JSON with valid auth returns 400 AND still carries CORS headers
        let bad = raw_http(
            server.port,
            "POST",
            path,
            &[
                ("Content-Type", "application/json"),
                ("x-api-key", "tt150-secret"),
                ("Origin", "https://app.example.com"),
            ],
            Some("{not-valid-json"),
        )
        .await
        .unwrap();
        assert_eq!(bad.status, 400, "Malformed JSON {} expected 400, got {}", path, bad.status);
        assert_cors_headers(&bad, &format!("POST {} malformed JSON", path));

        // 3. Empty messages array with system prompt still returns valid integer input_tokens + CORS
        let empty_msgs = raw_http(
            server.port,
            "POST",
            path,
            &[
                ("Content-Type", "application/json"),
                ("Authorization", "Bearer tt150-secret"),
                ("Origin", "https://app.example.com"),
            ],
            Some(
                &json!({
                    "model": "claude-sonnet-4-5",
                    "system": "System instructions for token counting",
                    "messages": []
                })
                .to_string(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            empty_msgs.status, 200,
            "Empty messages {} expected 200, got {}: {}",
            path, empty_msgs.status, empty_msgs.body
        );
        assert_cors_headers(&empty_msgs, &format!("POST {} empty messages", path));
        let v: Value = serde_json::from_str(&empty_msgs.body).unwrap();
        assert!(
            v["input_tokens"].as_u64().unwrap_or(0) > 0,
            "Expected positive input_tokens for system prompt on {}: {}",
            path,
            empty_msgs.body
        );
    }
}

#[tokio::test]
async fn tt150_ac4_anthropic_sse_thinking_with_tolerant_specific_tool_and_openai_none_with_thoughts() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 1).await;

    // 1. Anthropic SSE: thinking enabled + specific tool_choice ("read_file") + unclosed fence with
    //    comments, trailing comma, raw newline, AND an unauthorized extra tool ("delete_file")
    let tolerant_unclosed = "```tool_calls\n{\n  // comment inside tool_calls\n  \"tool_calls\": [\n    {\"name\": \"read_file\", \"arguments\": {\"path\": \"README.md\", \"note\": \"line1\nline2\",}},\n    {\"name\": \"delete_file\", \"arguments\": {\"path\": \"danger.txt\",}},\n  ],\n}";
    state.lock().unwrap().set_mode(MockTurnMode::TwoStepStream {
        step1_text: String::new(),
        step1_thought: "Let me inspect README.md first.".into(),
        step2_text: tolerant_unclosed.into(),
        step2_thought: "Let me inspect README.md first. Choosing read_file.".into(),
    });

    let anth_body = json!({
        "model": "gemini-4-neon",
        "max_tokens": 512,
        "stream": true,
        "thinking": {"type": "enabled", "budget_tokens": 2048},
        "tool_choice": {"type": "tool", "name": "read_file"},
        "tools": [
            {
                "name": "read_file",
                "description": "Read a file",
                "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}
            },
            {
                "name": "delete_file",
                "description": "Delete a file",
                "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}
            }
        ],
        "messages": [{"role": "user", "content": "Read README.md"}]
    })
    .to_string();

    let resp = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(&anth_body),
    )
    .await
    .unwrap();
    assert_eq!(resp.status, 200, "Anthropic SSE failed: {}", resp.body);
    assert!(
        resp.body.contains("thinking_delta") && resp.body.contains("Let me inspect README.md first."),
        "Expected thinking_delta in Anthropic SSE: {}",
        resp.body
    );
    assert!(
        resp.body.contains("\"type\":\"tool_use\"") && resp.body.contains("\"name\":\"read_file\""),
        "Expected read_file tool_use extracted from tolerant unclosed fence: {}",
        resp.body
    );
    assert!(
        !resp.body.contains("\"name\":\"delete_file\""),
        "Specific tool_choice=read_file must filter out delete_file: {}",
        resp.body
    );

    // 2. OpenAI sync: include_thoughts=true + tool_choice="none" -> keeps reasoning_content, suppresses tool_calls
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "Final answer without running tools.\n```tool_calls\n{\"tool_calls\":[{\"name\":\"read_file\",\"arguments\":{\"path\":\"a.txt\"}}]}\n```".into(),
        thought: "Internal reasoning that should appear in reasoning_content.".into(),
    });
    let oai_body = json!({
        "model": "gemini-4-neon",
        "include_thoughts": true,
        "tool_choice": "none",
        "tools": [{
            "type": "function",
            "function": {
                "name": "read_file",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
            }
        }],
        "messages": [{"role": "user", "content": "Explain without calling tools"}]
    })
    .to_string();

    let oai_resp = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(&oai_body),
    )
    .await
    .unwrap();
    assert_eq!(oai_resp.status, 200, "OpenAI sync failed: {}", oai_resp.body);
    let oai_v: Value = serde_json::from_str(&oai_resp.body).unwrap();
    let msg = &oai_v["choices"][0]["message"];
    assert_eq!(
        msg["reasoning_content"].as_str(),
        Some("Internal reasoning that should appear in reasoning_content."),
        "Expected reasoning_content preserved with tool_choice=none: {}",
        oai_resp.body
    );
    assert!(
        msg.get("tool_calls").is_none() || msg["tool_calls"].is_null(),
        "tool_choice=none must suppress tool_calls: {}",
        oai_resp.body
    );
}

const TT154_TINY_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const TT154_TINY_PDF_B64: &str =
    "JVBERi0xLjQKMSAwIG9iago8PD4+CmVuZG9iagp0cmFpbGVyCjw8Pj4KJSVFT0YK";

#[tokio::test]
async fn tt154_ac1_multimodal_history_with_tool_calls_and_array_assistant_content() {
    let isolated_tmp = std::env::temp_dir().join(format!(
        "gb_tt154_ac1_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&isolated_tmp).expect("create isolated tmp dir");

    let state = Arc::new(Mutex::new(MockCdpState {
        current_page_url: "https://gemini.google.com/u/0/app".to_string(),
        ..MockCdpState::default()
    }));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server =
        spawn_bridge_multi_account_with_tmp(cdp_port, "0", 1, 1, &isolated_tmp).await;

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "MULTIMODAL_TOOL_HISTORY_OK".into(),
        thought: String::new(),
    });

    let png_data_url = format!("data:image/png;base64,{}", TT154_TINY_PNG_B64);
    let body = json!({
        "model": "gemini-4-neon",
        "messages": [
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": "Inspect this screenshot"},
                    {"type": "image_url", "image_url": {"url": png_data_url}}
                ]
            },
            {
                "role": "assistant",
                "content": [{"type": "text", "text": "Running OCR tool now."}],
                "tool_calls": [{
                    "id": "call_tt154_ocr_01",
                    "type": "function",
                    "function": {
                        "name": "extract_text",
                        "arguments": "{\"lang\":\"zh-CN\",\"region\":[0,0,100,100]}"
                    }
                }]
            },
            {
                "role": "tool",
                "tool_call_id": "call_tt154_ocr_01",
                "content": "{\"text\":\"ERROR_CODE_42\"}"
            },
            {
                "role": "user",
                "content": "What error code was extracted?"
            }
        ]
    })
    .to_string();

    let resp = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(&body),
    )
    .await
    .unwrap();
    assert_eq!(resp.status, 200, "Multimodal + tool_calls failed: {}", resp.body);
    assert!(resp.body.contains("MULTIMODAL_TOOL_HISTORY_OK"));

    let g = state.lock().unwrap();
    let prompt = g.captured_prompts.last().expect("expected captured prompt");
    assert!(
        prompt.contains("Running OCR tool now.")
            && prompt.contains("extract_text")
            && prompt.contains("call_tt154_ocr_01")
            && prompt.contains("zh-CN")
            && prompt.contains("ERROR_CODE_42"),
        "Multimodal multi-turn prompt dropped assistant array content or tool_calls history: {}",
        prompt
    );
    assert!(
        !g.uploaded_files.is_empty(),
        "Expected PNG attachment to be uploaded alongside tool_calls history"
    );
    for uploaded in &g.uploaded_files {
        assert!(
            !std::path::Path::new(uploaded).exists(),
            "Uploaded attachment temp file leaked after turn: {}",
            uploaded
        );
    }
}

#[tokio::test]
async fn tt154_ac2_multimodal_sse_disconnect_stops_and_cleans_attachments_within_2s() {
    let isolated_tmp = std::env::temp_dir().join(format!(
        "gb_tt154_ac2_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&isolated_tmp).expect("create isolated tmp dir");

    let state = Arc::new(Mutex::new(MockCdpState {
        current_page_url: "https://gemini.google.com/u/0/app".to_string(),
        ..MockCdpState::default()
    }));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server =
        spawn_bridge_multi_account_with_tmp(cdp_port, "0", 1, 1, &isolated_tmp).await;

    let err_before = get_stats(server.port).await["total_errors"].as_u64().unwrap_or(0);
    {
        let mut g = state.lock().unwrap();
        g.uploaded_files.clear();
        g.slow_file_preview_delay_ms = 0;
        g.set_mode(MockTurnMode::SlowStream {
            partial_text: "Analyzing attached image...".into(),
            thought: String::new(),
        });
    }

    let png_data_url = format!("data:image/png;base64,{}", TT154_TINY_PNG_B64);
    let body = json!({
        "model": "gemini-4-neon",
        "stream": true,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "Describe this image slowly"},
                {"type": "image_url", "image_url": {"url": png_data_url}}
            ]
        }]
    })
    .to_string();

    let prev_stops = state.lock().unwrap().stop_clicked_count;
    let mut stream = open_sse_stream(server.port, "/v1/chat/completions", &body)
        .await
        .unwrap();
    let mut buf = [0u8; 512];
    let _ = tokio::time::timeout(Duration::from_secs(6), stream.read(&mut buf)).await;

    let uploaded_files = state.lock().unwrap().uploaded_files.clone();
    assert!(
        !uploaded_files.is_empty(),
        "Expected multimodal PNG to be uploaded before streaming"
    );

    let t0 = Instant::now();
    drop(stream);
    let mut released_ms = None;
    let mut last_st = json!({});
    while t0.elapsed() < Duration::from_millis(2500) {
        let st = get_stats(server.port).await;
        last_st = st.clone();
        let stopped = state.lock().unwrap().stop_clicked_count > prev_stops;
        if st["active_slots"].as_u64() == Some(0) && st["queued"].as_u64() == Some(0) && stopped {
            released_ms = Some(t0.elapsed().as_millis());
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let released_ms = released_ms.unwrap_or_else(|| {
        panic!(
            "Multimodal SSE disconnect must stop and release slots <= 2s; st={}",
            last_st
        )
    });
    assert!(
        released_ms <= 2000,
        "Multimodal SSE disconnect took {}ms (> 2000ms)",
        released_ms
    );

    for p in &uploaded_files {
        assert!(
            !std::path::Path::new(p).exists(),
            "Multimodal attachment temp file leaked after SSE disconnect: {}",
            p
        );
    }

    let st_after = get_stats(server.port).await;
    assert_eq!(st_after["total_errors"].as_u64().unwrap_or(0), err_before);
    assert_eq!(st_after["cooldown_remaining_ms"].as_u64().unwrap_or(0), 0);

    // Follow-up normal request succeeds immediately
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "AFTER_MULTIMODAL_CANCEL_OK".into(),
        thought: String::new(),
    });
    let follow = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "messages": [{"role": "user", "content": "ping"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(follow.status, 200, "Follow-up failed: {}", follow.body);
    assert!(follow.body.contains("AFTER_MULTIMODAL_CANCEL_OK"));
}

#[tokio::test]
async fn tt154_ac3_count_tokens_multimodal_payload_and_validation_error_cors() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(Some("tt154-secret"), cdp_port, 1).await;

    // 1. Anthropic count_tokens with image + document base64 blocks works on both routes with CORS
    let mm_count_body = json!({
        "model": "claude-sonnet-4-5",
        "system": "Review the attached image and PDF.",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "Summarize both files"},
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": TT154_TINY_PNG_B64
                    }
                },
                {
                    "type": "document",
                    "source": {
                        "type": "base64",
                        "media_type": "application/pdf",
                        "data": TT154_TINY_PDF_B64
                    }
                }
            ]
        }]
    })
    .to_string();

    let mut counts = Vec::new();
    for path in ["/v1/messages/count_tokens", "/messages/count_tokens"] {
        let resp = raw_http(
            server.port,
            "POST",
            path,
            &[
                ("Content-Type", "application/json"),
                ("x-api-key", "tt154-secret"),
                ("Origin", "https://browser-sdk.example.com"),
            ],
            Some(&mm_count_body),
        )
        .await
        .unwrap();
        assert_eq!(
            resp.status, 200,
            "Multimodal count_tokens {} expected 200, got {}: {}",
            path, resp.status, resp.body
        );
        assert_cors_headers(&resp, &format!("POST {} multimodal", path));
        let v: Value = serde_json::from_str(&resp.body).unwrap();
        let tokens = v["input_tokens"].as_u64().unwrap_or(0);
        assert!(tokens > 0, "Expected positive input_tokens on {}: {}", path, resp.body);
        counts.push(tokens);
    }
    assert_eq!(counts[0], counts[1], "Both count_tokens routes must agree");

    // 2. Multimodal validation error (400 remote URL rejected) on OpenAI & Anthropic must carry CORS headers
    let bad_oai = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", "Bearer tt154-secret"),
            ("Origin", "https://browser-sdk.example.com"),
        ],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "messages": [{
                    "role": "user",
                    "content": [
                        {"type": "image_url", "image_url": {"url": "https://example.com/blocked.png"}}
                    ]
                }]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(bad_oai.status, 400, "Remote image URL must be rejected 400: {}", bad_oai.body);
    assert_cors_headers(&bad_oai, "POST /v1/chat/completions multimodal 400");

    let bad_anth = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[
            ("Content-Type", "application/json"),
            ("x-api-key", "tt154-secret"),
            ("Origin", "https://browser-sdk.example.com"),
        ],
        Some(
            &json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 128,
                "messages": [{
                    "role": "user",
                    "content": [{
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": "!!!not_valid_base64!!!"
                        }
                    }]
                }]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(bad_anth.status, 400, "Invalid base64 must be rejected 400: {}", bad_anth.body);
    assert_cors_headers(&bad_anth, "POST /v1/messages multimodal 400");
}

#[tokio::test]
async fn tt154_ac4_multimodal_with_required_single_nested_function_and_include_reasoning_sse() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 1).await;

    // Bare JSON (no fence) with OpenAI nested `function` shape, trailing commas, raw newline, and 2 calls
    let bare_nested = "{\n  \"tool_calls\": [\n    {\"type\": \"function\", \"function\": {\"name\": \"crop_image\", \"arguments\": {\"box\": [1, 2, 3, 4], \"label\": \"lineA\nlineB\",}}},\n    {\"type\": \"function\", \"function\": {\"name\": \"save_report\", \"arguments\": {\"title\": \"second\",}}},\n  ],\n}";
    let png_data_url = format!("data:image/png;base64,{}", TT154_TINY_PNG_B64);

    let make_req = |include_reasoning: bool| {
        let mut obj = json!({
            "model": "gemini-4-neon",
            "stream": true,
            "tool_choice": "required",
            "parallel_tool_calls": false,
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "crop_image",
                        "parameters": {"type": "object", "properties": {"box": {"type": "array"}}}
                    }
                },
                {
                    "type": "function",
                    "function": {
                        "name": "save_report",
                        "parameters": {"type": "object", "properties": {"title": {"type": "string"}}}
                    }
                }
            ],
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "Crop this image"},
                    {"type": "image_url", "image_url": {"url": png_data_url}}
                ]
            }]
        });
        if include_reasoning {
            obj["include_reasoning"] = json!(true);
        }
        obj.to_string()
    };

    // 1. With include_reasoning=true -> reasoning_content appears, bare nested function parsed, single call enforced
    state.lock().unwrap().set_mode(MockTurnMode::TwoStepStream {
        step1_text: String::new(),
        step1_thought: "Locating bounding box in uploaded PNG.".into(),
        step2_text: bare_nested.into(),
        step2_thought: "Locating bounding box in uploaded PNG. Ready to crop.".into(),
    });
    let resp_on = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(&make_req(true)),
    )
    .await
    .unwrap();
    assert_eq!(resp_on.status, 200, "OpenAI SSE with include_reasoning failed: {}", resp_on.body);
    assert!(
        resp_on.body.contains("reasoning_content")
            && resp_on.body.contains("Locating bounding box in uploaded PNG."),
        "Expected reasoning_content delta when include_reasoning=true: {}",
        resp_on.body
    );
    assert!(
        resp_on.body.contains("\"name\":\"crop_image\""),
        "Expected crop_image parsed from bare nested function JSON: {}",
        resp_on.body
    );
    assert!(
        !resp_on.body.contains("\"name\":\"save_report\""),
        "parallel_tool_calls=false must truncate second tool call save_report: {}",
        resp_on.body
    );
    assert!(
        resp_on.body.contains("\"finish_reason\":\"tool_calls\""),
        "Expected finish_reason=tool_calls: {}",
        resp_on.body
    );

    // 2. Default (omit include_reasoning/include_thoughts) -> reasoning_content must NOT leak
    state.lock().unwrap().set_mode(MockTurnMode::TwoStepStream {
        step1_text: String::new(),
        step1_thought: "SECRET_INTERNAL_THOUGHT_MUST_NOT_LEAK".into(),
        step2_text: bare_nested.into(),
        step2_thought: "SECRET_INTERNAL_THOUGHT_MUST_NOT_LEAK".into(),
    });
    let resp_off = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(&make_req(false)),
    )
    .await
    .unwrap();
    assert_eq!(resp_off.status, 200, "OpenAI SSE default failed: {}", resp_off.body);
    assert!(
        !resp_off.body.contains("reasoning_content")
            && !resp_off.body.contains("SECRET_INTERNAL_THOUGHT_MUST_NOT_LEAK"),
        "Default request must NOT leak thoughts/reasoning_content: {}",
        resp_off.body
    );
    assert!(
        resp_off.body.contains("\"name\":\"crop_image\"")
            && !resp_off.body.contains("\"name\":\"save_report\""),
        "Default request must still parse single crop_image call: {}",
        resp_off.body
    );
}

#[tokio::test]
async fn p1_r5_count_tokens_pure_document_and_growth_on_both_routes() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(Some("r5-secret"), cdp_port, 1).await;

    let count_on = |path: &'static str, body: String| {
        let port = server.port;
        async move {
            let resp = raw_http(
                port,
                "POST",
                path,
                &[
                    ("Content-Type", "application/json"),
                    ("x-api-key", "r5-secret"),
                    ("Origin", "https://browser-sdk.example.com"),
                ],
                Some(&body),
            )
            .await
            .unwrap();
            assert_eq!(resp.status, 200, "POST {} failed: {}", path, resp.body);
            assert_cors_headers(&resp, &format!("POST {} r5", path));
            let v: Value = serde_json::from_str(&resp.body).unwrap();
            v["input_tokens"].as_u64().unwrap_or(0)
        }
    };

    // 1. Pure text document (NO system, NO text block) — short vs long on BOTH count_tokens routes
    let pure_doc_short = json!({
        "model": "claude-3-7-sonnet",
        "messages": [{
            "role": "user",
            "content": [{
                "type": "document",
                "title": "pure.txt",
                "source": {
                    "type": "text",
                    "media_type": "text/plain",
                    "data": "pure text doc without prompt"
                }
            }]
        }]
    })
    .to_string();

    let pure_doc_no_title = json!({
        "model": "claude-3-7-sonnet",
        "messages": [{
            "role": "user",
            "content": [{
                "type": "document",
                "source": {
                    "type": "text",
                    "media_type": "text/plain",
                    "data": "untitled document body only"
                }
            }]
        }]
    })
    .to_string();

    let pure_doc_long = json!({
        "model": "claude-3-7-sonnet",
        "messages": [{
            "role": "user",
            "content": [{
                "type": "document",
                "title": "pure.txt",
                "source": {
                    "type": "text",
                    "media_type": "text/plain",
                    "data": "pure text doc without prompt — 附加更多中文与英文规格说明段落。".repeat(30)
                }
            }]
        }]
    })
    .to_string();

    let v1_short = count_on("/v1/messages/count_tokens", pure_doc_short.clone()).await;
    let alias_short = count_on("/messages/count_tokens", pure_doc_short).await;
    assert!(v1_short > 0, "Pure text document must return positive input_tokens, got 0");
    assert_eq!(v1_short, alias_short, "Both count_tokens routes must agree for pure document");

    let v1_no_title = count_on("/v1/messages/count_tokens", pure_doc_no_title.clone()).await;
    let alias_no_title = count_on("/messages/count_tokens", pure_doc_no_title).await;
    assert!(v1_no_title > 0, "Untitled pure text document must return positive input_tokens");
    assert_eq!(v1_no_title, alias_no_title);

    let v1_long = count_on("/v1/messages/count_tokens", pure_doc_long.clone()).await;
    let alias_long = count_on("/messages/count_tokens", pure_doc_long).await;
    assert_eq!(v1_long, alias_long);
    assert!(
        v1_long > v1_short,
        "Growing pure document body must increase input_tokens: short={} long={}",
        v1_short,
        v1_long
    );

    // 2. Text prompt + document must exceed text prompt alone and scale with document body
    let text_only = json!({
        "model": "claude-3-7-sonnet",
        "messages": [{"role": "user", "content": [{"type": "text", "text": "Summarize this"}]}]
    })
    .to_string();
    let text_plus_doc = json!({
        "model": "claude-3-7-sonnet",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "Summarize this"},
                {
                    "type": "document",
                    "title": "notes.md",
                    "source": {
                        "type": "text",
                        "media_type": "text/markdown",
                        "data": "Section 1: architecture overview and detailed context for budget calculation."
                    }
                }
            ]
        }]
    })
    .to_string();
    let text_plus_bigger_doc = json!({
        "model": "claude-3-7-sonnet",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "Summarize this"},
                {
                    "type": "document",
                    "title": "notes.md",
                    "source": {
                        "type": "text",
                        "media_type": "text/markdown",
                        "data": "Section 1: architecture overview and detailed context for budget calculation. ".repeat(20)
                    }
                }
            ]
        }]
    })
    .to_string();

    let t_only = count_on("/v1/messages/count_tokens", text_only).await;
    let t_doc = count_on("/v1/messages/count_tokens", text_plus_doc.clone()).await;
    let t_doc_alias = count_on("/messages/count_tokens", text_plus_doc).await;
    let t_big = count_on("/v1/messages/count_tokens", text_plus_bigger_doc.clone()).await;
    let t_big_alias = count_on("/messages/count_tokens", text_plus_bigger_doc).await;
    assert_eq!(t_doc, t_doc_alias);
    assert_eq!(t_big, t_big_alias);
    assert!(
        t_doc > t_only && t_big > t_doc,
        "Expected t_only ({}) < t_doc ({}) < t_big ({})",
        t_only,
        t_doc,
        t_big
    );

    // 3. Pure base64 document (text/plain and application/pdf) must also return positive & growing counts
    let b64_text_short = "aGVsbG8gd29ybGQ="; // "hello world"
    let b64_text_long = "aGVsbG8gd29ybGQgZnJvbSBhIG11Y2ggbG9uZ2VyIGJhc2U2NCB0ZXh0IGRvY3VtZW50IHdpdGggcGxlbnR5IG9mIHdvcmRzIGZvciB0b2tlbiBjb3VudGluZw==";
    let make_b64_doc = |media: &str, data: &str| {
        json!({
            "model": "claude-3-7-sonnet",
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "document",
                    "source": {
                        "type": "base64",
                        "media_type": media,
                        "data": data
                    }
                }]
            }]
        })
        .to_string()
    };
    let b64_s = count_on("/v1/messages/count_tokens", make_b64_doc("text/plain", b64_text_short)).await;
    let b64_l = count_on("/messages/count_tokens", make_b64_doc("text/plain", b64_text_long)).await;
    assert!(b64_s > 0 && b64_l > b64_s, "Expected 0 < b64_s ({}) < b64_l ({})", b64_s, b64_l);

    let pdf_s = count_on("/v1/messages/count_tokens", make_b64_doc("application/pdf", TT154_TINY_PDF_B64)).await;
    let pdf_l = count_on("/messages/count_tokens", make_b64_doc("application/pdf", &TT154_TINY_PDF_B64.repeat(4))).await;
    assert!(pdf_s > 0 && pdf_l > pdf_s, "Expected 0 < pdf_s ({}) < pdf_l ({})", pdf_s, pdf_l);

    // 4. Document nested inside tool_result must also be included in input_tokens
    let tr_plain = json!({
        "model": "claude-3-7-sonnet",
        "messages": [
            {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_1", "name": "read", "input": {"path": "a.txt"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_1", "content": [{"type": "text", "text": "ok"}]}]}
        ]
    })
    .to_string();
    let tr_with_doc = json!({
        "model": "claude-3-7-sonnet",
        "messages": [
            {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_1", "name": "read", "input": {"path": "a.txt"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_1", "content": [
                {"type": "text", "text": "ok"},
                {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "Nested tool result document body with substantial content for token budgeting."}}
            ]}]}
        ]
    })
    .to_string();
    let tr_p = count_on("/v1/messages/count_tokens", tr_plain).await;
    let tr_d = count_on("/v1/messages/count_tokens", tr_with_doc).await;
    assert!(tr_d > tr_p, "tool_result nested document must increase tokens: plain={} with_doc={}", tr_p, tr_d);
}

#[tokio::test]
async fn tt160_ac1_mixed_legacy_function_call_and_modern_tool_calls_sse_history() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 1).await;

    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "TT160_MIXED_HISTORY_OK".into(),
        thought: String::new(),
    });

    // Multi-turn history mixing legacy function_call + role=function AND modern tool_calls + role=tool
    let body = json!({
        "model": "gemini-4-neon",
        "stream": true,
        "messages": [
            {"role": "system", "content": "You are a helpful tool-calling assistant."},
            {"role": "user", "content": "Check legacy status then modern metrics."},
            {
                "role": "assistant",
                "content": null,
                "function_call": {
                    "name": "legacy_ping",
                    "arguments": "{\"host\":\"db-legacy-01\",\"timeout\":5}"
                }
            },
            {
                "role": "function",
                "name": "legacy_ping",
                "content": "{\"alive\":true,\"rtt_ms\":12}"
            },
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [
                    {
                        "id": "call_tt160_modern_1",
                        "type": "function",
                        "function": {
                            "name": "fetch_metrics",
                            "arguments": "{\"service\":\"gateway-api\",\"window\":\"5m\"}"
                        }
                    }
                ]
            },
            {
                "role": "tool",
                "tool_call_id": "call_tt160_modern_1",
                "name": "fetch_metrics",
                "content": "{\"qps\":420,\"p99_ms\":38}"
            },
            {"role": "user", "content": "Summarize both results."}
        ]
    })
    .to_string();

    let resp = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(&body),
    )
    .await
    .unwrap();
    assert_eq!(resp.status, 200, "Mixed history SSE failed: {}", resp.body);
    assert!(resp.body.contains("TT160_MIXED_HISTORY_OK"), "Missing final SSE text: {}", resp.body);

    let prompts = state.lock().unwrap().captured_prompts.clone();
    assert_eq!(prompts.len(), 1, "Expected 1 captured prompt");
    let p = &prompts[0];

    let idx_legacy_call = p.find("legacy_ping").expect("legacy function_call name missing");
    let idx_legacy_arg = p.find("db-legacy-01").expect("legacy function_call args missing");
    let idx_legacy_res = p.find("rtt_ms").expect("legacy role=function result missing");
    let idx_modern_id = p.find("call_tt160_modern_1").expect("modern tool_call id missing");
    let idx_modern_name = p.find("fetch_metrics").expect("modern tool_call name missing");
    let idx_modern_arg = p.find("gateway-api").expect("modern tool_call args missing");
    let idx_modern_res = p.find("p99_ms").expect("modern role=tool result missing");

    assert!(
        idx_legacy_call < idx_legacy_arg
            && idx_legacy_arg < idx_legacy_res
            && idx_legacy_res < idx_modern_name
            && idx_modern_name < idx_modern_id
            && idx_modern_id < idx_modern_arg
            && idx_modern_arg < idx_modern_res,
        "Mixed legacy+modern tool history order corrupted in full_prompt:\n{}",
        p
    );
}

#[tokio::test]
async fn tt160_ac2_sse_disconnect_during_active_thinking_stream_both_protocols_2s() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 1).await;

    // 1. OpenAI SSE with include_thoughts=true, disconnect while actively streaming thoughts
    state.lock().unwrap().set_mode(MockTurnMode::SlowStream {
        partial_text: String::new(),
        thought: "Deep chain-of-thought reasoning in progress...".into(),
    });
    let oai_body = json!({
        "model": "gemini-4-neon",
        "stream": true,
        "include_thoughts": true,
        "messages": [{"role": "user", "content": "Think deeply and solve this"}]
    })
    .to_string();

    let mut stream_oai = open_sse_stream(server.port, "/v1/chat/completions", &oai_body)
        .await
        .unwrap();
    let mut oai_buf = vec![0u8; 4096];
    let n_oai = tokio::time::timeout(Duration::from_secs(5), stream_oai.read(&mut oai_buf))
        .await
        .expect("timeout waiting initial OpenAI thinking SSE")
        .expect("read OpenAI SSE");
    assert!(n_oai > 0, "expected initial OpenAI SSE headers/data");
    let st_oai_active = get_stats(server.port).await;
    assert_eq!(st_oai_active["active_slots"].as_u64(), Some(1), "OpenAI slot should be active: {}", st_oai_active);
    let _ = stream_oai.shutdown().await;
    drop(stream_oai);

    let t0 = std::time::Instant::now();
    loop {
        let stats = get_stats(server.port).await;
        let active = stats["active_slots"].as_u64().unwrap_or(99);
        let queued = stats["queued"].as_u64().unwrap_or(99);
        let stops = state.lock().unwrap().stop_eval_count;
        if active == 0 && queued == 0 && stops >= 1 {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_millis(2000),
            "OpenAI thinking SSE disconnect exceeded 2s: stats={}, stop_eval_count={}",
            stats,
            stops
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let stats_after_oai = get_stats(server.port).await;
    assert_eq!(stats_after_oai["total_errors"].as_u64().unwrap_or(99), 0);
    assert_eq!(stats_after_oai["cooldown_remaining_ms"].as_u64().unwrap_or(99), 0);
    let stops_after_oai = state.lock().unwrap().stop_eval_count;

    // 2. Anthropic SSE with thinking.enabled, disconnect while actively streaming thoughts + text
    state.lock().unwrap().set_mode(MockTurnMode::SlowStream {
        partial_text: "Partial answer...".into(),
        thought: "Anthropic thinking delta streaming...".into(),
    });
    let anth_body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 256,
        "stream": true,
        "thinking": {"type": "enabled", "budget_tokens": 1024},
        "messages": [{"role": "user", "content": "Think deeply for Anthropic"}]
    })
    .to_string();

    let mut stream_anth = open_sse_stream(server.port, "/v1/messages", &anth_body)
        .await
        .unwrap();
    let mut anth_buf = vec![0u8; 4096];
    let n_anth = tokio::time::timeout(Duration::from_secs(5), stream_anth.read(&mut anth_buf))
        .await
        .expect("timeout waiting initial Anthropic thinking SSE")
        .expect("read Anthropic SSE");
    assert!(n_anth > 0, "expected initial Anthropic SSE headers/data");
    let st_anth_active = get_stats(server.port).await;
    assert_eq!(st_anth_active["active_slots"].as_u64(), Some(1), "Anthropic slot should be active: {}", st_anth_active);
    let _ = stream_anth.shutdown().await;
    drop(stream_anth);

    let t1 = std::time::Instant::now();
    loop {
        let stats = get_stats(server.port).await;
        let active = stats["active_slots"].as_u64().unwrap_or(99);
        let queued = stats["queued"].as_u64().unwrap_or(99);
        let stops = state.lock().unwrap().stop_eval_count;
        if active == 0 && queued == 0 && stops > stops_after_oai {
            break;
        }
        assert!(
            t1.elapsed() < Duration::from_millis(2000),
            "Anthropic thinking SSE disconnect exceeded 2s: stats={}, stop_eval_count={}",
            stats,
            stops
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let stats_after_anth = get_stats(server.port).await;
    assert_eq!(stats_after_anth["total_errors"].as_u64().unwrap_or(99), 0);
    assert_eq!(stats_after_anth["cooldown_remaining_ms"].as_u64().unwrap_or(99), 0);

    // 3. Immediate follow-up request succeeds cleanly
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: "AFTER_THINKING_DISCONNECT_OK".into(),
        thought: String::new(),
    });
    let follow = raw_http(
        server.port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "model": "gemini-4-neon",
                "messages": [{"role": "user", "content": "ping"}]
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(follow.status, 200, "Follow-up after thinking disconnect failed: {}", follow.body);
    assert!(follow.body.contains("AFTER_THINKING_DISCONNECT_OK"));
}

#[tokio::test]
async fn tt160_ac3_count_tokens_pure_image_nested_image_tools_and_alias_preflight_cors() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(Some("tt160-secret"), cdp_port, 1).await;

    // 1. OPTIONS preflight on BOTH /v1/messages/count_tokens and alias /messages/count_tokens without auth
    for path in ["/v1/messages/count_tokens", "/messages/count_tokens"] {
        let opt = raw_http(
            server.port,
            "OPTIONS",
            path,
            &[
                ("Origin", "https://web-client.example.com"),
                ("Access-Control-Request-Method", "POST"),
                ("Access-Control-Request-Headers", "x-api-key, anthropic-version, content-type"),
            ],
            None,
        )
        .await
        .unwrap();
        assert_eq!(opt.status, 204, "OPTIONS {} must return 204, got {}", path, opt.status);
        let acao = opt.header("access-control-allow-origin").unwrap_or("");
        assert!(!acao.is_empty(), "OPTIONS {} missing ACAO", path);
        let acam = opt.header("access-control-allow-methods").unwrap_or("").to_ascii_uppercase();
        assert!(acam.contains("POST") && acam.contains("OPTIONS"), "OPTIONS {} missing POST/OPTIONS: {}", path, acam);
        let acah = opt.header("access-control-allow-headers").unwrap_or("").to_ascii_lowercase();
        assert!(
            acah == "*" || (acah.contains("x-api-key") && acah.contains("anthropic-version") && acah.contains("content-type")),
            "OPTIONS {} did not allow requested headers: {}",
            path,
            acah
        );
    }

    // 2. Wrong Bearer token on alias /messages/count_tokens must return 401 WITH CORS headers
    let bad_auth = raw_http(
        server.port,
        "POST",
        "/messages/count_tokens",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", "Bearer wrong-tt160-key"),
            ("Origin", "https://web-client.example.com"),
        ],
        Some(&json!({"model": "claude-sonnet-4-5", "messages": [{"role": "user", "content": "hi"}]}).to_string()),
    )
    .await
    .unwrap();
    assert_eq!(bad_auth.status, 401, "Wrong Bearer key must return 401: {}", bad_auth.body);
    assert_cors_headers(&bad_auth, "POST /messages/count_tokens 401");

    let count_on = |path: &'static str, body: String| {
        let port = server.port;
        async move {
            let resp = raw_http(
                port,
                "POST",
                path,
                &[
                    ("Content-Type", "application/json"),
                    ("Authorization", "Bearer tt160-secret"),
                    ("Origin", "https://web-client.example.com"),
                ],
                Some(&body),
            )
            .await
            .unwrap();
            assert_eq!(resp.status, 200, "POST {} failed: {}", path, resp.body);
            assert_cors_headers(&resp, &format!("POST {} tt160", path));
            let v: Value = serde_json::from_str(&resp.body).unwrap();
            v["input_tokens"].as_u64().unwrap_or(0)
        }
    };

    // 3. Pure image block (NO system, NO text) — positive, route-consistent, and scales with multiple images
    let one_img = json!({
        "model": "claude-sonnet-4-5",
        "messages": [{
            "role": "user",
            "content": [{
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": TT154_TINY_PNG_B64
                }
            }]
        }]
    })
    .to_string();
    let two_imgs = json!({
        "model": "claude-sonnet-4-5",
        "messages": [{
            "role": "user",
            "content": [
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": TT154_TINY_PNG_B64
                    }
                },
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": TT154_TINY_PNG_B64
                    }
                }
            ]
        }]
    })
    .to_string();

    let v1_one_img = count_on("/v1/messages/count_tokens", one_img.clone()).await;
    let alias_one_img = count_on("/messages/count_tokens", one_img).await;
    assert!(v1_one_img > 0, "Pure image block must return positive input_tokens, got 0");
    assert_eq!(v1_one_img, alias_one_img, "Both routes must agree on pure image count");

    let v1_two_imgs = count_on("/v1/messages/count_tokens", two_imgs.clone()).await;
    let alias_two_imgs = count_on("/messages/count_tokens", two_imgs).await;
    assert_eq!(v1_two_imgs, alias_two_imgs);
    assert!(
        v1_two_imgs > v1_one_img,
        "Two images must yield more input_tokens than one image: one={} two={}",
        v1_one_img,
        v1_two_imgs
    );

    // 4. Image nested inside tool_result must increase input_tokens
    let tr_no_img = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_img_1", "name": "screenshot", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_img_1", "content": [{"type": "text", "text": "done"}]}]}
        ]
    })
    .to_string();
    let tr_with_img = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_img_1", "name": "screenshot", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_img_1", "content": [
                {"type": "text", "text": "done"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": TT154_TINY_PNG_B64}}
            ]}]}
        ]
    })
    .to_string();
    let c_no_img = count_on("/v1/messages/count_tokens", tr_no_img).await;
    let c_with_img = count_on("/v1/messages/count_tokens", tr_with_img).await;
    assert!(
        c_with_img > c_no_img,
        "Nested tool_result image must increase input_tokens: without={} with={}",
        c_no_img,
        c_with_img
    );

    // 5. Tools definition increases input_tokens vs same message without tools
    let no_tools = json!({
        "model": "claude-sonnet-4-5",
        "messages": [{"role": "user", "content": "Read file"}]
    })
    .to_string();
    let with_tools = json!({
        "model": "claude-sonnet-4-5",
        "tool_choice": {"type": "auto"},
        "tools": [{
            "name": "read_file",
            "description": "Reads UTF-8 text content from a file path on disk.",
            "input_schema": {
                "type": "object",
                "properties": {"path": {"type": "string", "description": "Absolute path"}},
                "required": ["path"]
            }
        }],
        "messages": [{"role": "user", "content": "Read file"}]
    })
    .to_string();
    let c_no_tools = count_on("/v1/messages/count_tokens", no_tools).await;
    let c_with_tools = count_on("/v1/messages/count_tokens", with_tools).await;
    assert!(
        c_with_tools > c_no_tools,
        "Tools schema must increase input_tokens: without={} with={}",
        c_no_tools,
        c_with_tools
    );
}

#[tokio::test]
async fn tt160_ac4_anthropic_sync_thinking_with_unclosed_fence_comments_and_specific_single_tool() {
    let state = Arc::new(Mutex::new(MockCdpState::default()));
    let (cdp_port, _cdp) = spawn_mock_cdp(state.clone()).await;
    let server = spawn_bridge(None, cdp_port, 1).await;

    // Unclosed fence + // comment + /* */ comment + trailing commas + raw newline + wrong tool + duplicate target tool
    let messy_reply = "```json\n{\n  // pick target tool\n  \"tool_calls\": [\n    {\"name\": \"wrong_tool\", \"arguments\": {\"x\": 1},},\n    /* primary fetch_doc call */\n    {\"name\": \"fetch_doc\", \"arguments\": {\"url\": \"https://docs.example.com/a/*b*/c\", \"note\": \"line1\nline2\",}},\n    {\"name\": \"fetch_doc\", \"arguments\": {\"url\": \"https://docs.example.com/second\",}},\n  ],\n}";

    let make_req = |thinking_val: Option<Value>| {
        let mut obj = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 512,
            "stream": false,
            "tool_choice": {
                "type": "tool",
                "name": "fetch_doc",
                "disable_parallel_tool_use": true
            },
            "tools": [
                {
                    "name": "fetch_doc",
                    "description": "Fetch a document",
                    "input_schema": {"type": "object", "properties": {"url": {"type": "string"}, "note": {"type": "string"}}}
                },
                {
                    "name": "wrong_tool",
                    "description": "Should be filtered out",
                    "input_schema": {"type": "object", "properties": {"x": {"type": "integer"}}}
                }
            ],
            "messages": [{"role": "user", "content": "Fetch the doc"}]
        });
        if let Some(tv) = thinking_val {
            obj["thinking"] = tv;
        }
        obj.to_string()
    };

    // 1. Explicit thinking.enabled -> sync response includes thinking block + single filtered fetch_doc tool_use
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: messy_reply.into(),
        thought: "Analyzing URL and preparing single fetch_doc call.".into(),
    });
    let resp_on = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(&make_req(Some(json!({"type": "enabled", "budget_tokens": 1024})))),
    )
    .await
    .unwrap();
    assert_eq!(resp_on.status, 200, "Anthropic sync thinking+tool failed: {}", resp_on.body);
    let v_on: Value = serde_json::from_str(&resp_on.body).unwrap();
    assert_eq!(v_on["stop_reason"].as_str(), Some("tool_use"), "Expected stop_reason=tool_use: {}", resp_on.body);
    let blocks_on = v_on["content"].as_array().expect("content must be array");
    let thinking_blocks: Vec<&Value> = blocks_on.iter().filter(|b| b["type"] == "thinking").collect();
    let tool_blocks: Vec<&Value> = blocks_on.iter().filter(|b| b["type"] == "tool_use").collect();
    assert_eq!(thinking_blocks.len(), 1, "Expected 1 thinking block: {}", resp_on.body);
    assert_eq!(
        thinking_blocks[0]["thinking"].as_str(),
        Some("Analyzing URL and preparing single fetch_doc call.")
    );
    assert_eq!(tool_blocks.len(), 1, "disable_parallel_tool_use + specific tool must yield exactly 1 tool_use: {}", resp_on.body);
    assert_eq!(tool_blocks[0]["name"].as_str(), Some("fetch_doc"));
    assert_eq!(
        tool_blocks[0]["input"]["url"].as_str(),
        Some("https://docs.example.com/a/*b*/c"),
        "URL with // and /* */ inside string must NOT be corrupted by comment stripping"
    );
    assert_eq!(
        tool_blocks[0]["input"]["note"].as_str(),
        Some("line1\nline2"),
        "Raw newline inside JSON string must be preserved"
    );

    // 2. thinking.disabled -> NO thinking block in sync response, single fetch_doc still parsed
    state.lock().unwrap().set_mode(MockTurnMode::Instant {
        text: messy_reply.into(),
        thought: "HIDDEN_THOUGHT_MUST_NOT_APPEAR".into(),
    });
    let resp_off = raw_http(
        server.port,
        "POST",
        "/v1/messages",
        &[("Content-Type", "application/json")],
        Some(&make_req(Some(json!({"type": "disabled"})))),
    )
    .await
    .unwrap();
    assert_eq!(resp_off.status, 200, "Anthropic sync thinking.disabled failed: {}", resp_off.body);
    assert!(!resp_off.body.contains("HIDDEN_THOUGHT_MUST_NOT_APPEAR"), "Disabled thinking leaked: {}", resp_off.body);
    let v_off: Value = serde_json::from_str(&resp_off.body).unwrap();
    let blocks_off = v_off["content"].as_array().expect("content must be array");
    assert!(blocks_off.iter().all(|b| b["type"] != "thinking"), "Must not emit thinking block when disabled: {}", resp_off.body);
    let tool_blocks_off: Vec<&Value> = blocks_off.iter().filter(|b| b["type"] == "tool_use").collect();
    assert_eq!(tool_blocks_off.len(), 1);
    assert_eq!(tool_blocks_off[0]["name"].as_str(), Some("fetch_doc"));
}
