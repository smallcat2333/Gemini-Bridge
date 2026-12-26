#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod appearance;
mod client_config;
mod single_instance;

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, Mutex};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_LOG_LINES: usize = 300;

struct ActiveCliHandle {
    run_id: u64,
    pid: Option<u32>,
    kill_tx: Option<oneshot::Sender<()>>,
    job: Option<proc_control::ProcessTreeJob>,
}

struct AppState {
    gateway_child: Mutex<Option<Child>>,
    gateway_pid: Mutex<Option<u32>>,
    gateway_port: Mutex<Option<u16>>,
    cli_run_seq: AtomicU64,
    cli_active: Mutex<Option<ActiveCliHandle>>,
    logs: Mutex<VecDeque<String>>,
    http: reqwest::Client,
    sse_http: reqwest::Client,
    events_stream_seq: AtomicU64,
    events_stream_stop: Mutex<Option<oneshot::Sender<()>>>,
    minimize_to_tray: AtomicBool,
    is_exiting: AtomicBool,
    tray_start_item: Mutex<Option<MenuItem<tauri::Wry>>>,
    tray_stop_item: Mutex<Option<MenuItem<tauri::Wry>>>,
}

impl AppState {
    fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(240))
            .build()
            .expect("failed to build reqwest client");
        let sse_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("failed to build reqwest sse client");
        Self {
            gateway_child: Mutex::new(None),
            gateway_pid: Mutex::new(None),
            gateway_port: Mutex::new(None),
            cli_run_seq: AtomicU64::new(0),
            cli_active: Mutex::new(None),
            logs: Mutex::new(VecDeque::with_capacity(MAX_LOG_LINES)),
            http,
            sse_http,
            events_stream_seq: AtomicU64::new(0),
            events_stream_stop: Mutex::new(None),
            minimize_to_tray: AtomicBool::new(true),
            is_exiting: AtomicBool::new(false),
            tray_start_item: Mutex::new(None),
            tray_stop_item: Mutex::new(None),
        }
    }

    async fn push_log(&self, line: String) {
        let mut guard = self.logs.lock().await;
        if guard.len() >= MAX_LOG_LINES {
            guard.pop_front();
        }
        guard.push_back(line);
    }
}

#[derive(Debug, Clone, Serialize)]
struct EnvInfo {
    default_binary: String,
    default_workdir: String,
    gateway_running: bool,
    gateway_pid: Option<u32>,
    gateway_port: Option<u16>,
}

#[derive(Debug, Clone, Deserialize)]
struct StartGatewayArgs {
    binary_path: String,
    host: String,
    port: u16,
    cdp_port: u16,
    max_concurrency: usize,
    mode: String,
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    headless: bool,
    api_key: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct GatewayProcStatus {
    running: bool,
    pid: Option<u32>,
    port: Option<u16>,
}

#[derive(Debug, Clone, Deserialize)]
struct ProxyHttpArgs {
    port: u16,
    method: String,
    path: String,
    body: Option<String>,
    api_key: Option<String>,
    session_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct StreamHttpArgs {
    req_id: String,
    port: u16,
    method: String,
    path: String,
    body: Option<String>,
    api_key: Option<String>,
    session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct GatewayStreamLinePayload {
    req_id: String,
    line: String,
}

#[derive(Debug, Clone, Deserialize)]
struct OpenBrowserArgs {
    gateway_port: u16,
    cdp_port: u16,
    #[serde(default)]
    api_key: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct ProxyHttpResult {
    status: u16,
    ok: bool,
    duration_ms: u64,
    body: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RunCliArgs {
    binary_path: String,
    workdir: String,
    prompt: String,
    driver: String,
    cdp_port: u16,
    #[serde(default)]
    headless: bool,
    #[serde(default)]
    permission_mode: Option<String>,
    model: String,
    exec_proxy: bool,
    exec_backend: String,
    pi_args: Option<String>,
    new_chat: bool,
    timeout: u64,
}

#[derive(Debug, Clone, Serialize)]
struct CliEventPayload {
    kind: String,
    line: String,
}

#[derive(Debug, Clone, Deserialize)]
struct StartEventsStreamArgs {
    port: u16,
    #[serde(default)]
    api_key: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct GatewayMgmtEventPayload {
    id: Option<String>,
    event: String,
    data: String,
}

#[derive(Debug, Clone, Serialize)]
struct GatewayEventStatusPayload {
    state: String,
    attempt: u32,
    detail: String,
}

#[derive(Debug, Clone, Deserialize)]
struct NotifyPermissionArgs {
    title: String,
    body: String,
    #[serde(default)]
    pending_count: usize,
    #[serde(default)]
    focus_window: bool,
    #[serde(default = "default_true_flag")]
    system_notify: bool,
}

fn default_true_flag() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSseFrame {
    id: Option<String>,
    event: String,
    data: String,
}

#[derive(Default)]
struct SseFrameParser {
    buf: Vec<u8>,
    event_name: Option<String>,
    event_id: Option<String>,
    data_lines: Vec<String>,
}

impl SseFrameParser {
    fn push_chunk(&mut self, chunk: &[u8]) -> Vec<ParsedSseFrame> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = self.buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&raw)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            if line.is_empty() {
                if let Some(frame) = self.flush_frame() {
                    frames.push(frame);
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, val) = match line.split_once(':') {
                Some((k, v)) => (k, v.strip_prefix(' ').unwrap_or(v)),
                None => (line.as_str(), ""),
            };
            match field {
                "event" => self.event_name = Some(val.to_string()),
                "id" => {
                    if !val.contains('\0') {
                        self.event_id = Some(val.to_string());
                    }
                }
                "data" => self.data_lines.push(val.to_string()),
                _ => {}
            }
        }
        frames
    }

    fn flush_frame(&mut self) -> Option<ParsedSseFrame> {
        if self.data_lines.is_empty() && self.event_name.is_none() {
            return None;
        }
        let data = self.data_lines.join("\n");
        let event = self
            .event_name
            .take()
            .unwrap_or_else(|| "message".to_string());
        let id = self.event_id.clone();
        self.data_lines.clear();
        if data.is_empty() && event == "message" {
            return None;
        }
        Some(ParsedSseFrame { id, event, data })
    }
}

fn format_tray_tooltip(pending_count: usize) -> String {
    if pending_count > 0 {
        format!("Gemini Bridge · {pending_count} 条待人工审批")
    } else {
        "Gemini Bridge · Desktop Harness".to_string()
    }
}

fn update_tray_tooltip_for_pending(app: &AppHandle, pending_count: usize) {
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_tooltip(Some(format_tray_tooltip(pending_count)));
    }
}

fn extract_pending_count_from_sse(event_name: &str, data: &str) -> Option<usize> {
    let val: serde_json::Value = serde_json::from_str(data).ok()?;
    if event_name == "snapshot" {
        return val.get("pending").and_then(|v| v.as_array()).map(|a| a.len());
    }
    val.get("pending_count")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
}

#[cfg(windows)]
fn spawn_windows_toast_nonblocking(title: String, body: String) {
    if std::env::var("GEMINI_BRIDGE_DISABLE_SYSTEM_NOTIFY")
        .ok()
        .as_deref()
        == Some("1")
    {
        return;
    }
    let script = r#"try {
  [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null
  [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] > $null
  $t = [System.Security.SecurityElement]::Escape($env:GB_NOTIFY_TITLE)
  $b = [System.Security.SecurityElement]::Escape($env:GB_NOTIFY_BODY)
  $xml = New-Object Windows.Data.Xml.Dom.XmlDocument
  $xml.LoadXml("<toast><visual><binding template='ToastText02'><text id='1'>$t</text><text id='2'>$b</text></binding></visual></toast>")
  $toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
  $appId = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
  [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($appId).Show($toast)
} catch {}"#;
    tokio::spawn(async move {
        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .env("GB_NOTIFY_TITLE", title)
        .env("GB_NOTIFY_BODY", body)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        cmd.creation_flags(CREATE_NO_WINDOW);
        let _ = cmd.status().await;
    });
}

#[cfg(not(windows))]
fn spawn_windows_toast_nonblocking(_title: String, _body: String) {}

#[tauri::command]
async fn start_events_stream(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    args: StartEventsStreamArgs,
) -> Result<(), String> {
    let seq = state.events_stream_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let prior = {
        let mut guard = state.events_stream_stop.lock().await;
        guard.replace(stop_tx)
    };
    if let Some(tx) = prior {
        let _ = tx.send(());
    }

    let state_arc = Arc::clone(state.inner());
    let sse_http = state_arc.sse_http.clone();
    let url = format!("http://127.0.0.1:{}/api/events", args.port);
    let api_key = args
        .api_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    tokio::spawn(async move {
        let mut last_event_id: Option<String> = None;
        let mut attempt: u32 = 0;
        let mut backoff_secs: u64 = 1;
        let mut ended_unauthorized = false;

        loop {
            if state_arc.events_stream_seq.load(Ordering::SeqCst) != seq {
                break;
            }
            attempt = attempt.saturating_add(1);
            let status_state = if attempt == 1 {
                "connecting"
            } else {
                "reconnecting"
            };
            let _ = app.emit(
                "gateway-event-status",
                GatewayEventStatusPayload {
                    state: status_state.to_string(),
                    attempt,
                    detail: format!("正在连接 {url}"),
                },
            );

            let mut req = sse_http
                .get(&url)
                .header("Accept", "text/event-stream")
                .header("Cache-Control", "no-cache");
            if let Some(ref key) = api_key {
                req = req
                    .header("Authorization", format!("Bearer {key}"))
                    .header("x-api-key", key.as_str());
            }
            if let Some(ref lid) = last_event_id {
                req = req.header("Last-Event-ID", lid.as_str());
            }

            let resp_res = tokio::select! {
                biased;
                _ = &mut stop_rx => break,
                res = req.send() => res,
            };

            match resp_res {
                Ok(mut resp) => {
                    let code = resp.status().as_u16();
                    if code == 401 {
                        ended_unauthorized = true;
                        let _ = app.emit(
                            "gateway-event-status",
                            GatewayEventStatusPayload {
                                state: "unauthorized".to_string(),
                                attempt,
                                detail: "管理事件流鉴权失败 (401)，请核对顶栏 API Key".to_string(),
                            },
                        );
                        break;
                    }
                    if !resp.status().is_success() {
                        let _ = app.emit(
                            "gateway-event-status",
                            GatewayEventStatusPayload {
                                state: "reconnecting".to_string(),
                                attempt,
                                detail: format!("事件流响应异常 (HTTP {code})，{backoff_secs}s 后重连"),
                            },
                        );
                    } else {
                        backoff_secs = 1;
                        let _ = app.emit(
                            "gateway-event-status",
                            GatewayEventStatusPayload {
                                state: "connected".to_string(),
                                attempt,
                                detail: "事件流已连接".to_string(),
                            },
                        );

                        let mut parser = SseFrameParser::default();
                        loop {
                            let next_chunk = tokio::select! {
                                biased;
                                _ = &mut stop_rx => {
                                    return;
                                }
                                chunk = resp.chunk() => chunk,
                            };
                            match next_chunk {
                                Ok(Some(bytes)) => {
                                    if state_arc.events_stream_seq.load(Ordering::SeqCst) != seq {
                                        return;
                                    }
                                    for frame in parser.push_chunk(&bytes) {
                                        if let Some(ref fid) = frame.id {
                                            if !fid.is_empty() {
                                                last_event_id = Some(fid.clone());
                                            }
                                        }
                                        if let Some(cnt) =
                                            extract_pending_count_from_sse(&frame.event, &frame.data)
                                        {
                                            update_tray_tooltip_for_pending(&app, cnt);
                                        }
                                        let _ = app.emit(
                                            "gateway-event",
                                            GatewayMgmtEventPayload {
                                                id: frame.id,
                                                event: frame.event,
                                                data: frame.data,
                                            },
                                        );
                                    }
                                }
                                Ok(None) => break,
                                Err(_) => break,
                            }
                        }
                    }
                }
                Err(err) => {
                    let _ = app.emit(
                        "gateway-event-status",
                        GatewayEventStatusPayload {
                            state: "reconnecting".to_string(),
                            attempt,
                            detail: format!("事件流连接中断 ({err})，{backoff_secs}s 后重试"),
                        },
                    );
                }
            }

            let wait = Duration::from_secs(backoff_secs);
            backoff_secs = (backoff_secs * 2).min(8);
            tokio::select! {
                biased;
                _ = &mut stop_rx => break,
                _ = tokio::time::sleep(wait) => {}
            }
        }

        if !ended_unauthorized && state_arc.events_stream_seq.load(Ordering::SeqCst) == seq {
            let _ = app.emit(
                "gateway-event-status",
                GatewayEventStatusPayload {
                    state: "disconnected".to_string(),
                    attempt,
                    detail: "事件流已停止".to_string(),
                },
            );
        }
    });

    Ok(())
}

#[tauri::command]
async fn stop_events_stream(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.events_stream_seq.fetch_add(1, Ordering::SeqCst);
    let prior = {
        let mut guard = state.events_stream_stop.lock().await;
        guard.take()
    };
    if let Some(tx) = prior {
        let _ = tx.send(());
    }
    Ok(())
}

#[tauri::command]
async fn notify_permission_request(
    app: AppHandle,
    args: NotifyPermissionArgs,
) -> Result<(), String> {
    update_tray_tooltip_for_pending(&app, args.pending_count);
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.request_user_attention(Some(tauri::UserAttentionType::Informational));
    }
    if args.focus_window {
        restore_main_window(&app);
    }
    if args.system_notify {
        spawn_windows_toast_nonblocking(args.title, args.body);
    }
    Ok(())
}

fn detect_default_paths() -> (String, String) {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("gemini-bridge.exe"));
            if let Some(p1) = dir.parent() {
                candidates.push(p1.join("gemini-bridge.exe"));
                if let Some(p2) = p1.parent() {
                    candidates.push(p2.join("target").join("release").join("gemini-bridge.exe"));
                    if let Some(p3) = p2.parent() {
                        candidates.push(p3.join("target").join("release").join("gemini-bridge.exe"));
                        if let Some(p4) = p3.parent() {
                            candidates.push(
                                p4.join("target").join("release").join("gemini-bridge.exe"),
                            );
                        }
                    }
                }
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("target").join("release").join("gemini-bridge.exe"));
        if let Some(p1) = cwd.parent() {
            candidates.push(p1.join("target").join("release").join("gemini-bridge.exe"));
            if let Some(p2) = p1.parent() {
                candidates.push(p2.join("target").join("release").join("gemini-bridge.exe"));
            }
        }
    }

    let binary = candidates
        .into_iter()
        .find(|p| p.exists())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "gemini-bridge.exe".to_string());

    let workdir = PathBuf::from(&binary)
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| {
            std::env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| ".".to_string())
        });

    (binary, workdir)
}

fn locate_browser_exe() -> Result<PathBuf, String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"] {
        if let Ok(base) = std::env::var(env_key) {
            let b = PathBuf::from(base);
            candidates.push(b.join("Google\\Chrome\\Application\\chrome.exe"));
            candidates.push(b.join("Microsoft\\Edge\\Application\\msedge.exe"));
        }
    }
    candidates
        .into_iter()
        .find(|p| p.exists())
        .ok_or_else(|| "未找到本机 Chrome 或 Edge 浏览器可执行文件".to_string())
}

fn default_chrome_profile_dir() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local_app_data)
            .join("gemini-bridge")
            .join("chrome-profile");
    }
    std::env::temp_dir().join("gemini-bridge-chrome-profile")
}

#[tauri::command]
async fn get_env_info(state: State<'_, Arc<AppState>>) -> Result<EnvInfo, String> {
    let (default_binary, default_workdir) = detect_default_paths();
    let (pid, port) = check_gateway_alive_with_port(&state).await;
    Ok(EnvInfo {
        default_binary,
        default_workdir,
        gateway_running: pid.is_some(),
        gateway_pid: pid,
        gateway_port: port,
    })
}

async fn check_gateway_alive_with_port(state: &Arc<AppState>) -> (Option<u32>, Option<u16>) {
    let mut child_guard = state.gateway_child.lock().await;
    if let Some(child) = child_guard.as_mut() {
        match child.try_wait() {
            Ok(Some(_)) => {
                *child_guard = None;
                *state.gateway_pid.lock().await = None;
                *state.gateway_port.lock().await = None;
                (None, None)
            }
            Ok(None) => {
                let pid = *state.gateway_pid.lock().await;
                let port = *state.gateway_port.lock().await;
                (pid, port)
            }
            Err(_) => {
                *child_guard = None;
                *state.gateway_pid.lock().await = None;
                *state.gateway_port.lock().await = None;
                (None, None)
            }
        }
    } else {
        (None, None)
    }
}

#[tauri::command]
async fn gateway_status(state: State<'_, Arc<AppState>>) -> Result<GatewayProcStatus, String> {
    let (pid, port) = check_gateway_alive_with_port(&state).await;
    Ok(GatewayProcStatus {
        running: pid.is_some(),
        pid,
        port,
    })
}

#[tauri::command]
async fn get_gateway_logs(state: State<'_, Arc<AppState>>) -> Result<Vec<String>, String> {
    Ok(state.logs.lock().await.iter().cloned().collect())
}

#[tauri::command]
async fn clear_gateway_logs(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.logs.lock().await.clear();
    Ok(())
}

#[tauri::command]
async fn open_chrome_browser(
    state: State<'_, Arc<AppState>>,
    args: OpenBrowserArgs,
) -> Result<String, String> {
    // 1. If the gateway is online, ask it to activate/unminimize the Gemini Web tab via CDP.
    let scheme = "http";
    let gw_url = format!("{scheme}://127.0.0.1:{}/api/browser/open", args.gateway_port);
    let mut req = state.http.post(&gw_url).timeout(Duration::from_millis(2200));
    if let Some(key) = args.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req
            .header("Authorization", format!("Bearer {}", key.trim()))
            .header("x-api-key", key.trim());
    }
    if let Ok(resp) = req.send().await {
        let status = resp.status();
        if status.is_success() {
            // Also nudge Chrome executable with the same profile so Windows brings the window in front.
            if let Ok(exe) = locate_browser_exe() {
                let profile = default_chrome_profile_dir();
                let _ = Command::new(exe)
                    .arg(format!("--remote-debugging-port={}", args.cdp_port))
                    .arg(format!("--user-data-dir={}", profile.display()))
                    .arg("--no-first-run")
                    .arg("--no-default-browser-check")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
            return Ok("已激活 Gemini Web 浏览器窗口".to_string());
        }
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err("网关已启用 API Key 鉴权（401），请在控制台顶栏填写匹配的 API Key 后再试".to_string());
        }
        if let Ok(err_txt) = resp.text().await {
            if err_txt.contains("无头模式") || err_txt.contains("Headless") {
                return Err("当前处于无头模式 (Headless)，没有可见窗口；如需登录或查看页面，请先在顶栏切换为「有头模式」".to_string());
            }
        }
    }

    // 2. Gateway offline: launch Chrome/Edge directly with the persistent CDP profile so user can log in.
    let exe = locate_browser_exe()?;
    let profile = default_chrome_profile_dir();
    std::fs::create_dir_all(&profile)
        .map_err(|e| format!("无法创建浏览器 Profile 目录 {}: {e}", profile.display()))?;

    let web_scheme = "https";
    let web_host = "gemini.google.com";
    let target_url = format!("{web_scheme}://{web_host}/app");

    Command::new(&exe)
        .arg(format!("--remote-debugging-port={}", args.cdp_port))
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(&target_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动浏览器失败: {e}"))?;

    Ok(format!("已拉起 Chrome 调试窗口 (CDP :{})", args.cdp_port))
}

#[tauri::command]
async fn start_gateway(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    args: StartGatewayArgs,
) -> Result<GatewayProcStatus, String> {
    let (alive_pid, alive_port) = check_gateway_alive_with_port(&state).await;
    if let Some(pid) = alive_pid {
        return Ok(GatewayProcStatus {
            running: true,
            pid: Some(pid),
            port: alive_port,
        });
    }

    let mut cmd = Command::new(&args.binary_path);
    cmd.arg("serve")
        .arg("--host")
        .arg(&args.host)
        .arg("--port")
        .arg(args.port.to_string())
        .arg("--cdp-port")
        .arg(args.cdp_port.to_string())
        .arg("--max-concurrency")
        .arg(args.max_concurrency.max(1).to_string())
        .arg("--mode")
        .arg(&args.mode)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if args.headless {
        cmd.arg("--headless");
    }
    if let Some(pm) = args
        .permission_mode
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        cmd.arg("--permission-mode").arg(pm.trim());
    }
    if let Some(th) = args
        .thinking
        .as_deref()
        .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        cmd.arg("--thinking").arg(th.trim());
    }
    if let Some(key) = args.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
        cmd.arg("--api-key").arg(key.trim());
    }

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 {}: {e}", args.binary_path))?;
    let pid = child.id();

    if let Some(stderr) = child.stderr.take() {
        let app_clone = app.clone();
        let state_clone = Arc::clone(&state);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                state_clone.push_log(line.clone()).await;
                let _ = app_clone.emit("gateway-log", line);
            }
        });
    }
    if let Some(stdout) = child.stdout.take() {
        let app_clone = app.clone();
        let state_clone = Arc::clone(&state);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                state_clone.push_log(line.clone()).await;
                let _ = app_clone.emit("gateway-log", line);
            }
        });
    }

    *state.gateway_child.lock().await = Some(child);
    *state.gateway_pid.lock().await = pid;
    *state.gateway_port.lock().await = Some(args.port);

    let start_msg = format!(
        "[harness] started gemini-bridge serve (pid={:?}) on {}:{} (cdp={}, headless={})",
        pid, args.host, args.port, args.cdp_port, args.headless
    );
    state.push_log(start_msg.clone()).await;
    let _ = app.emit("gateway-log", start_msg);

    Ok(GatewayProcStatus {
        running: true,
        pid,
        port: Some(args.port),
    })
}

#[cfg(windows)]
mod proc_control {
    use std::ffi::c_void;
    use std::path::Path;

    const AF_INET: u32 = 2;
    const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const NO_ERROR: u32 = 0;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_BREAKAWAY_OK: u32 = 0x0000_0800;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    #[cfg(test)]
    const STILL_ACTIVE: u32 = 259;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcpRowOwnerPid {
        state: u32,
        local_addr: u32,
        local_port: u32,
        remote_addr: u32,
        remote_port: u32,
        owning_pid: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            tcp_table: *mut c_void,
            size: *mut u32,
            order: i32,
            ul_af: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn TerminateProcess(process: *mut c_void, exit_code: u32) -> i32;
        #[cfg(test)]
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn QueryFullProcessImageNameW(
            process: *mut c_void,
            flags: u32,
            exe_name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            info_class: u32,
            info: *const c_void,
            info_len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    /// Windows Job Object wrapper for CLI tasks.
    ///
    /// Uses `JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so that:
    /// - Long-lived Chromium/Edge browsers launched with `CREATE_BREAKAWAY_FROM_JOB` leave this Job
    ///   and survive CLI normal exit, explicit cancel, and tray quit (preserving login windows & shared gateways).
    /// - Any stray non-breakaway CLI / `exec-proxy` descendants are atomically cleaned up both on
    ///   CLI natural exit (`CloseHandle` triggers `KILL_ON_JOB_CLOSE`) and on explicit cancel / tray quit
    ///   (`TerminateJobObject`).
    pub struct ProcessTreeJob {
        handle: usize,
    }

    impl ProcessTreeJob {
        pub fn create_and_assign(pid: u32) -> Option<Self> {
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() {
                return None;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags =
                JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set_ok = unsafe {
                SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    &info as *const _ as *const c_void,
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if set_ok == 0 {
                unsafe { CloseHandle(job) };
                return None;
            }

            let proc_handle =
                unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
            if proc_handle.is_null() {
                unsafe { CloseHandle(job) };
                return None;
            }
            let assigned = unsafe { AssignProcessToJobObject(job, proc_handle) };
            unsafe { CloseHandle(proc_handle) };
            if assigned == 0 {
                unsafe { CloseHandle(job) };
                return None;
            }

            Some(Self {
                handle: job as usize,
            })
        }

        pub fn terminate(&mut self) -> bool {
            if self.handle == 0 {
                return false;
            }
            let h = self.handle as *mut c_void;
            let ok = unsafe { TerminateJobObject(h, 1) } != 0;
            unsafe { CloseHandle(h) };
            self.handle = 0;
            ok
        }
    }

    impl Drop for ProcessTreeJob {
        fn drop(&mut self) {
            if self.handle != 0 {
                unsafe { CloseHandle(self.handle as *mut c_void) };
                self.handle = 0;
            }
        }
    }

    pub fn terminate_process_tree(pid: Option<u32>, job: &mut Option<ProcessTreeJob>) -> bool {
        if let Some(mut j) = job.take() {
            if j.terminate() {
                return true;
            }
        }
        if let Some(p) = pid {
            // Belt-and-suspenders fallback when Job assignment was unavailable: kill full tree by PID.
            let mut tk = std::process::Command::new("taskkill");
            tk.args(["/F", "/T", "/PID", &p.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            use std::os::windows::process::CommandExt;
            tk.creation_flags(super::CREATE_NO_WINDOW);
            if tk.status().is_ok_and(|s| s.success()) {
                return true;
            }
            return terminate_pid(p);
        }
        false
    }

    #[cfg(test)]
    pub fn is_process_alive(pid: u32) -> bool {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(handle, &mut code) } != 0;
        unsafe { CloseHandle(handle) };
        ok && code == STILL_ACTIVE
    }

    pub fn find_listening_pid_on_port(port: u16) -> Option<u32> {
        let mut size: u32 = 0;
        let first = unsafe {
            GetExtendedTcpTable(
                std::ptr::null_mut(),
                &mut size,
                0,
                AF_INET,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if first != ERROR_INSUFFICIENT_BUFFER || size < 4 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let ret = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr() as *mut c_void,
                &mut size,
                0,
                AF_INET,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if ret != NO_ERROR {
            return None;
        }
        let count = u32::from_ne_bytes(buf[0..4].try_into().ok()?) as usize;
        let row_size = std::mem::size_of::<MibTcpRowOwnerPid>();
        for i in 0..count {
            let offset = 4 + i * row_size;
            if offset + row_size > buf.len() {
                break;
            }
            let row = unsafe {
                std::ptr::read_unaligned(buf.as_ptr().add(offset) as *const MibTcpRowOwnerPid)
            };
            let local_port = u16::from_be((row.local_port & 0xFFFF) as u16);
            if local_port == port && row.owning_pid != 0 {
                return Some(row.owning_pid);
            }
        }
        None
    }

    pub fn process_image_basename(pid: u32) -> Option<String> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let mut wide = vec![0u16; 1024];
        let mut len = wide.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, wide.as_mut_ptr(), &mut len) };
        unsafe { CloseHandle(handle) };
        if ok == 0 || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&wide[..len as usize]);
        Path::new(&full)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_ascii_lowercase())
    }

    pub fn terminate_pid(pid: u32) -> bool {
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if handle.is_null() {
            return false;
        }
        let ok = unsafe { TerminateProcess(handle, 1) } != 0;
        unsafe { CloseHandle(handle) };
        ok
    }

    pub fn terminate_external_gateway_on_port(port: u16) -> Result<Option<u32>, String> {
        let Some(pid) = find_listening_pid_on_port(port) else {
            return Ok(None);
        };
        let basename = process_image_basename(pid).unwrap_or_default();
        if basename != "gemini-bridge.exe" {
            return Err(format!(
                "端口 :{port} 当前监听进程为 '{}' (PID {pid})，非 gemini-bridge.exe，已拒绝终止",
                if basename.is_empty() { "unknown" } else { &basename }
            ));
        }
        if terminate_pid(pid) {
            Ok(Some(pid))
        } else {
            Err(format!("无法终止端口 :{port} 上的外部网关进程 (PID {pid})"))
        }
    }
}

#[cfg(not(windows))]
mod proc_control {
    pub struct ProcessTreeJob;

    impl ProcessTreeJob {
        pub fn create_and_assign(_pid: u32) -> Option<Self> {
            None
        }
    }

    pub fn terminate_process_tree(_pid: Option<u32>, _job: &mut Option<ProcessTreeJob>) -> bool {
        false
    }

    pub fn terminate_external_gateway_on_port(_port: u16) -> Result<Option<u32>, String> {
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopTarget {
    Managed,
    ExternalPort(u16),
    None,
}

fn resolve_stop_target(
    has_managed_child: bool,
    managed_port: Option<u16>,
    requested_port: Option<u16>,
) -> StopTarget {
    match (has_managed_child, managed_port, requested_port) {
        (true, _, None) => StopTarget::Managed,
        (true, Some(mp), Some(rp)) if mp == rp => StopTarget::Managed,
        (true, None, Some(_)) => StopTarget::Managed,
        (_, _, Some(rp)) => StopTarget::ExternalPort(rp),
        (false, _, None) => StopTarget::None,
    }
}

#[tauri::command]
async fn stop_gateway(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    port: Option<u16>,
) -> Result<GatewayProcStatus, String> {
    let (alive_pid, managed_port) = check_gateway_alive_with_port(&state).await;
    let target = resolve_stop_target(alive_pid.is_some(), managed_port, port);

    let msg = match target {
        StopTarget::Managed => {
            let taken_child = {
                let mut guard = state.gateway_child.lock().await;
                guard.take()
            };
            *state.gateway_pid.lock().await = None;
            *state.gateway_port.lock().await = None;
            if let Some(mut child) = taken_child {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            format!(
                "[harness] stopped managed gemini-bridge serve process (port={:?})",
                managed_port
            )
        }
        StopTarget::ExternalPort(target_port) => {
            match proc_control::terminate_external_gateway_on_port(target_port)? {
                Some(pid) => format!(
                    "[harness] stopped external gemini-bridge.exe (pid={pid}) on port :{target_port}"
                ),
                None => format!("[harness] no running gateway found on port :{target_port}"),
            }
        }
        StopTarget::None => "[harness] no managed gateway process to stop".to_string(),
    };

    state.push_log(msg.clone()).await;
    let _ = app.emit("gateway-log", msg);

    let (rem_pid, rem_port) = check_gateway_alive_with_port(&state).await;
    Ok(GatewayProcStatus {
        running: rem_pid.is_some(),
        pid: rem_pid,
        port: rem_port,
    })
}

#[tauri::command]
async fn gateway_http(
    state: State<'_, Arc<AppState>>,
    args: ProxyHttpArgs,
) -> Result<ProxyHttpResult, String> {
    let scheme = "http";
    let url = format!(
        "{scheme}://127.0.0.1:{}/{}",
        args.port,
        args.path.trim_start_matches('/')
    );
    let method = reqwest::Method::from_bytes(args.method.to_uppercase().as_bytes())
        .map_err(|e| format!("Invalid HTTP method: {e}"))?;

    let mut req = state.http.request(method, &url);
    if let Some(key) = args.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req
            .header("Authorization", format!("Bearer {}", key.trim()))
            .header("x-api-key", key.trim());
    }
    if let Some(sid) = args.session_id.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req.header("x-session-id", sid.trim());
    }
    if let Some(body) = args.body {
        req = req.header("Content-Type", "application/json").body(body);
    }

    let t0 = Instant::now();
    let resp = req.send().await.map_err(|e| format!("请求网关失败: {e}"))?;
    let status = resp.status().as_u16();
    let ok = resp.status().is_success();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("读取响应失败: {e}"))?;

    Ok(ProxyHttpResult {
        status,
        ok,
        duration_ms: t0.elapsed().as_millis() as u64,
        body,
    })
}

#[tauri::command]
async fn gateway_http_stream(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    args: StreamHttpArgs,
) -> Result<ProxyHttpResult, String> {
    let scheme = "http";
    let url = format!(
        "{scheme}://127.0.0.1:{}/{}",
        args.port,
        args.path.trim_start_matches('/')
    );
    let method = reqwest::Method::from_bytes(args.method.to_uppercase().as_bytes())
        .map_err(|e| format!("Invalid HTTP method: {e}"))?;

    let mut req = state.http.request(method, &url);
    if let Some(key) = args.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req
            .header("Authorization", format!("Bearer {}", key.trim()))
            .header("x-api-key", key.trim());
    }
    if let Some(sid) = args.session_id.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req.header("x-session-id", sid.trim());
    }
    if let Some(body) = args.body {
        req = req.header("Content-Type", "application/json").body(body);
    }

    let t0 = Instant::now();
    let mut resp = req.send().await.map_err(|e| format!("请求网关失败: {e}"))?;
    let status = resp.status().as_u16();
    let ok = resp.status().is_success();

    let mut all_bytes: Vec<u8> = Vec::new();
    let mut line_buf: Vec<u8> = Vec::new();

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("读取流式响应失败: {e}"))?
    {
        all_bytes.extend_from_slice(&chunk);
        line_buf.extend_from_slice(&chunk);

        while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
            let raw_line: Vec<u8> = line_buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&raw_line)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            if !line.is_empty() {
                let _ = app.emit(
                    "gateway-stream-line",
                    GatewayStreamLinePayload {
                        req_id: args.req_id.clone(),
                        line,
                    },
                );
            }
        }
    }

    if !line_buf.is_empty() {
        let line = String::from_utf8_lossy(&line_buf)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        if !line.is_empty() {
            let _ = app.emit(
                "gateway-stream-line",
                GatewayStreamLinePayload {
                    req_id: args.req_id,
                    line,
                },
            );
        }
    }

    Ok(ProxyHttpResult {
        status,
        ok,
        duration_ms: t0.elapsed().as_millis() as u64,
        body: String::from_utf8_lossy(&all_bytes).to_string(),
    })
}

#[tauri::command]
async fn run_cli_task(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    args: RunCliArgs,
) -> Result<i32, String> {
    {
        let prior = {
            let mut guard = state.cli_active.lock().await;
            guard.take()
        };
        if let Some(mut old) = prior {
            let _ = proc_control::terminate_process_tree(old.pid, &mut old.job);
            if let Some(tx) = old.kill_tx.take() {
                let _ = tx.send(());
            }
        }
    }

    let mut cmd = Command::new(&args.binary_path);
    cmd.arg("run")
        .arg("--driver")
        .arg(&args.driver)
        .arg("--cdp-port")
        .arg(args.cdp_port.to_string())
        .arg("--model")
        .arg(&args.model)
        .arg("--format")
        .arg("stream-json")
        .arg("--timeout")
        .arg(args.timeout.max(10).to_string())
        .arg("--prompt")
        .arg(&args.prompt)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if args.headless {
        cmd.arg("--headless");
    }
    if let Some(pm) = args
        .permission_mode
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        cmd.arg("--permission-mode").arg(pm.trim());
    }
    if args.new_chat {
        cmd.arg("--new-chat");
    }
    if args.exec_proxy {
        cmd.arg("--exec-proxy")
            .arg("--exec-backend")
            .arg(&args.exec_backend);
        if let Some(pa) = args.pi_args.as_deref().filter(|s| !s.trim().is_empty()) {
            cmd.arg("--pi-args").arg(pa.trim());
        }
    }
    if !args.workdir.trim().is_empty() {
        cmd.arg("--workdir").arg(args.workdir.trim());
        cmd.current_dir(args.workdir.trim());
    }

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法执行 {}: {e}", args.binary_path))?;

    let child_pid = child.id();
    let job = child_pid.and_then(proc_control::ProcessTreeJob::create_and_assign);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (kill_tx, kill_rx) = oneshot::channel::<()>();
    let run_id = state.cli_run_seq.fetch_add(1, Ordering::SeqCst) + 1;
    {
        let mut guard = state.cli_active.lock().await;
        *guard = Some(ActiveCliHandle {
            run_id,
            pid: child_pid,
            kill_tx: Some(kill_tx),
            job,
        });
    }

    let app_out = app.clone();
    let out_task = tokio::spawn(async move {
        if let Some(s) = stdout {
            let mut lines = BufReader::new(s).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = app_out.emit(
                    "cli-event",
                    CliEventPayload {
                        kind: "stdout".into(),
                        line,
                    },
                );
            }
        }
    });

    let app_err = app.clone();
    let err_task = tokio::spawn(async move {
        if let Some(s) = stderr {
            let mut lines = BufReader::new(s).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = app_err.emit(
                    "cli-event",
                    CliEventPayload {
                        kind: "stderr".into(),
                        line,
                    },
                );
            }
        }
    });

    let exit_code = tokio::select! {
        status = child.wait() => {
            status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1)
        }
        _ = kill_rx => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            -1
        }
    };

    {
        let mut guard = state.cli_active.lock().await;
        if guard.as_ref().is_some_and(|h| h.run_id == run_id) {
            *guard = None;
        }
    }

    let mut out_task = out_task;
    let mut err_task = err_task;
    if tokio::time::timeout(Duration::from_millis(400), &mut out_task)
        .await
        .is_err()
    {
        out_task.abort();
    }
    if tokio::time::timeout(Duration::from_millis(400), &mut err_task)
        .await
        .is_err()
    {
        err_task.abort();
    }
    Ok(exit_code)
}

#[tauri::command]
async fn stop_cli_task(state: State<'_, Arc<AppState>>) -> Result<bool, String> {
    let taken = {
        let mut guard = state.cli_active.lock().await;
        guard.take()
    };
    let Some(mut handle) = taken else {
        return Ok(false);
    };
    let tree_killed = proc_control::terminate_process_tree(handle.pid, &mut handle.job);
    let mut signaled = tree_killed;
    if let Some(tx) = handle.kill_tx.take() {
        signaled |= tx.send(()).is_ok();
    }
    Ok(signaled)
}

#[tauri::command]
async fn set_tray_gateway_state(state: State<'_, Arc<AppState>>, running: bool) -> Result<(), String> {
    let start_item = state.tray_start_item.lock().await.clone();
    let stop_item = state.tray_stop_item.lock().await.clone();
    if let Some(item) = start_item {
        let _ = item.set_enabled(!running);
    }
    if let Some(item) = stop_item {
        let _ = item.set_enabled(running);
    }
    Ok(())
}

#[tauri::command]
fn set_minimize_to_tray(state: State<'_, Arc<AppState>>, enabled: bool) -> bool {
    state.minimize_to_tray.store(enabled, Ordering::SeqCst);
    enabled
}

#[tauri::command]
fn get_minimize_to_tray(state: State<'_, Arc<AppState>>) -> bool {
    state.minimize_to_tray.load(Ordering::SeqCst)
}

#[tauri::command]
fn show_main_window(app: AppHandle) {
    restore_main_window(&app);
}

#[tauri::command]
fn hide_to_tray(app: AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
        let _ = window.emit("window-hidden-to-tray", true);
    }
}

fn restore_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        let _ = window.emit("window-restored-from-tray", true);
    }
}

fn kill_managed_children_nonblocking(state: &Arc<AppState>) {
    state.events_stream_seq.fetch_add(1, Ordering::SeqCst);
    if let Some(tx) = state
        .events_stream_stop
        .try_lock()
        .ok()
        .and_then(|mut g| g.take())
    {
        let _ = tx.send(());
    }
    let gw = state
        .gateway_child
        .try_lock()
        .ok()
        .and_then(|mut g| g.take());
    if let Some(mut child) = gw {
        let _ = child.start_kill();
    }
    let cli = state.cli_active.try_lock().ok().and_then(|mut g| g.take());
    if let Some(mut handle) = cli {
        let _ = proc_control::terminate_process_tree(handle.pid, &mut handle.job);
        if let Some(tx) = handle.kill_tx.take() {
            let _ = tx.send(());
        }
    }
}

fn setup_system_tray(
    app: &tauri::App,
    state: &Arc<AppState>,
) -> Result<(), Box<dyn std::error::Error>> {
    let show_item = MenuItem::with_id(app, "tray_show", "显示主窗口", true, None::<&str>)?;
    let permissions_item =
        MenuItem::with_id(app, "tray_permissions", "打开权限审批中心", true, None::<&str>)?;
    let clients_item =
        MenuItem::with_id(app, "tray_clients", "打开客户端接入中心", true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let start_gw_item = MenuItem::with_id(app, "tray_start_gw", "启动网关", true, None::<&str>)?;
    let stop_gw_item = MenuItem::with_id(app, "tray_stop_gw", "停止网关", false, None::<&str>)?;
    if let Ok(mut guard) = state.tray_start_item.try_lock() {
        *guard = Some(start_gw_item.clone());
    }
    if let Ok(mut guard) = state.tray_stop_item.try_lock() {
        *guard = Some(stop_gw_item.clone());
    }
    let browser_item =
        MenuItem::with_id(app, "tray_open_browser", "打开浏览器", true, None::<&str>)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(
        app,
        "tray_quit",
        "退出控制台（停止托管网关）",
        true,
        None::<&str>,
    )?;

    let menu = Menu::with_items(
        app,
        &[
            &show_item,
            &permissions_item,
            &clients_item,
            &sep1,
            &start_gw_item,
            &stop_gw_item,
            &browser_item,
            &sep2,
            &quit_item,
        ],
    )?;

    let tray_icon = tauri::image::Image::from_bytes(include_bytes!("../icons/icon.png"))
        .ok()
        .or_else(|| app.default_window_icon().cloned());

    let mut builder = TrayIconBuilder::with_id("main-tray")
        .tooltip("Gemini Bridge · Desktop Harness")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "tray_show" => restore_main_window(app),
            "tray_permissions" => {
                restore_main_window(app);
                let _ = app.emit("tray-navigate", "permissions");
            }
            "tray_clients" => {
                restore_main_window(app);
                let _ = app.emit("tray-navigate", "clients");
            }
            "tray_start_gw" => {
                let _ = app.emit("tray-action", "start-gateway");
            }
            "tray_stop_gw" => {
                let _ = app.emit("tray-action", "stop-gateway");
            }
            "tray_open_browser" => {
                let _ = app.emit("tray-action", "open-browser");
            }
            "tray_quit" => {
                if let Some(state) = app.try_state::<Arc<AppState>>() {
                    state.is_exiting.store(true, Ordering::SeqCst);
                    kill_managed_children_nonblocking(state.inner());
                }
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                restore_main_window(tray.app_handle());
            }
            _ => {}
        });

    if let Some(icon) = tray_icon {
        builder = builder.icon(icon);
    }

    builder.build(app)?;
    Ok(())
}

fn main() {
    let mut single_guard = match single_instance::acquire_default() {
        Ok(single_instance::AcquireOutcome::Primary(guard)) => Some(guard),
        Ok(single_instance::AcquireOutcome::AlreadyRunning { .. }) => {
            return;
        }
        Err(err) => {
            eprintln!("[harness] single-instance guard init warning: {err}");
            None
        }
    };

    let state = Arc::new(AppState::new());
    let state_for_setup = Arc::clone(&state);
    let state_for_exit = Arc::clone(&state);
    let state_for_window = Arc::clone(&state);

    let app = tauri::Builder::default()
        .manage(state)
        .setup(move |app| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = appearance::apply(&window, true);
                let _ = appearance::refresh(&window);
            }
            if let Err(err) = setup_system_tray(app, &state_for_setup) {
                eprintln!("[harness] system tray setup failed: {err}");
            }
            if let Some(guard) = single_guard.as_mut() {
                let handle = app.handle().clone();
                guard.spawn_activation_listener(move || {
                    restore_main_window(&handle);
                });
            }
            if let Some(guard) = single_guard.take() {
                app.manage(guard);
            }
            Ok(())
        })
        .on_window_event(move |window, event| {
            if window.label() == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    if !state_for_window.is_exiting.load(Ordering::SeqCst)
                        && state_for_window.minimize_to_tray.load(Ordering::SeqCst)
                    {
                        api.prevent_close();
                        let _ = window.hide();
                        let _ = window.emit("window-hidden-to-tray", true);
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_env_info,
            gateway_status,
            get_gateway_logs,
            clear_gateway_logs,
            open_chrome_browser,
            start_gateway,
            stop_gateway,
            gateway_http,
            gateway_http_stream,
            start_events_stream,
            stop_events_stream,
            notify_permission_request,
            run_cli_task,
            stop_cli_task,
            set_tray_gateway_state,
            set_minimize_to_tray,
            get_minimize_to_tray,
            show_main_window,
            hide_to_tray,
            client_config::inspect_client_configs,
            client_config::install_pi_config_local,
            client_config::install_claude_code_config,
            appearance::set_window_glass,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Gemini Bridge Harness");

    app.run(move |_app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            kill_managed_children_nonblocking(&state_for_exit);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn scoped_port_lookup_identifies_listener_and_refuses_non_gateway_process() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let pid = proc_control::find_listening_pid_on_port(port);
        assert_eq!(pid, Some(std::process::id()));

        // Current test binary is NOT gemini-bridge.exe, so scoped stop MUST refuse to kill it.
        let err = proc_control::terminate_external_gateway_on_port(port).unwrap_err();
        assert!(err.contains("非 gemini-bridge.exe"));

        drop(listener);
        assert_eq!(proc_control::find_listening_pid_on_port(port), None);
    }

    #[test]
    fn resolve_stop_target_binds_strictly_to_selected_port() {
        // Managed A on 14328, user selected 14328 -> stop managed A
        assert_eq!(resolve_stop_target(true, Some(14328), Some(14328)), StopTarget::Managed);
        // Managed A on 14328, user switched port to external B on 14329 -> NEVER kill managed A!
        assert_eq!(
            resolve_stop_target(true, Some(14328), Some(14329)),
            StopTarget::ExternalPort(14329)
        );
        // No managed child, user selected 14329 -> stop external port 14329
        assert_eq!(
            resolve_stop_target(false, None, Some(14329)),
            StopTarget::ExternalPort(14329)
        );
        // Managed child alive, no explicit port -> stop managed
        assert_eq!(resolve_stop_target(true, Some(14328), None), StopTarget::Managed);
        // Nothing managed, no port -> None
        assert_eq!(resolve_stop_target(false, None, None), StopTarget::None);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn active_cli_kill_terminates_entire_process_tree_including_descendant() {
        // Parent PowerShell spawns a detached/child sleeping process (simulating exec-proxy child)
        // and prints the descendant PID so we can verify the entire tree dies on cancel/exit.
        let mut cmd = Command::new("powershell");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$p = Start-Process -FilePath 'cmd.exe' -ArgumentList '/C ping -n 30 127.0.0.1 >nul' -WindowStyle Hidden -PassThru; Write-Output $p.Id; Start-Sleep -Seconds 30",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().unwrap();
        let parent_pid = child.id().expect("parent pid");
        let job = proc_control::ProcessTreeJob::create_and_assign(parent_pid);
        assert!(job.is_some(), "Job Object must be created and assigned to parent PID");

        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let pid_line = tokio::time::timeout(Duration::from_secs(6), lines.next_line())
            .await
            .expect("timed out waiting for grandchild PID")
            .unwrap()
            .expect("expected grandchild PID line");
        let grandchild_pid: u32 = pid_line.trim().parse().expect("valid grandchild PID");
        assert!(
            proc_control::is_process_alive(grandchild_pid),
            "grandchild process should be alive before cancel"
        );

        let (kill_tx, kill_rx) = oneshot::channel::<()>();
        let state = Arc::new(AppState::new());
        {
            let mut guard = state.cli_active.lock().await;
            *guard = Some(ActiveCliHandle {
                run_id: 1,
                pid: Some(parent_pid),
                kill_tx: Some(kill_tx),
                job,
            });
        }

        let runner = tokio::spawn(async move {
            tokio::select! {
                status = child.wait() => status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1),
                _ = kill_rx => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    -1
                }
            }
        });

        // Exercise the exact same nonblocking kill path used by stop_cli_task and tray exit
        kill_managed_children_nonblocking(&state);

        let _ = tokio::time::timeout(Duration::from_secs(3), runner)
            .await
            .expect("parent runner should finish promptly");

        // Wait briefly for OS handle cleanup and assert BOTH parent and descendant are dead
        let mut grandchild_dead = false;
        for _ in 0..30 {
            if !proc_control::is_process_alive(grandchild_pid) {
                grandchild_dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            grandchild_dead,
            "descendant exec-proxy process (PID {grandchild_pid}) must be terminated with parent"
        );
        assert!(
            !proc_control::is_process_alive(parent_pid),
            "parent CLI process (PID {parent_pid}) must be terminated"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn cli_normal_exit_preserves_browser_and_cancel_preserves_breakaway_browser() {
        let win_spawn_cs = r#"
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class WinSpawn {
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct STARTUPINFO {
        public int cb; public string lpReserved; public string lpDesktop; public string lpTitle;
        public int dwX; public int dwY; public int dwXSize; public int dwYSize;
        public int dwXCountChars; public int dwYCountChars; public int dwFillAttribute; public int dwFlags;
        public short wShowWindow; public short cbReserved2; public IntPtr lpReserved2;
        public IntPtr hStdInput; public IntPtr hStdOutput; public IntPtr hStdError;
    }
    [StructLayout(LayoutKind.Sequential)]
    public struct PROCESS_INFORMATION {
        public IntPtr hProcess; public IntPtr hThread; public int dwProcessId; public int dwThreadId;
    }
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool CreateProcessW(string app, string cmd, IntPtr pa, IntPtr ta, bool inherit, uint flags, IntPtr env, string cwd, ref STARTUPINFO si, out PROCESS_INFORMATION pi);
    [DllImport("kernel32.dll")]
    public static extern bool CloseHandle(IntPtr h);
    public static int SpawnBreakaway(string cmdLine) {
        var si = new STARTUPINFO(); si.cb = Marshal.SizeOf(typeof(STARTUPINFO));
        PROCESS_INFORMATION pi;
        uint flags = 0x08000000u | 0x01000000u; // CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB
        if (!CreateProcessW(null, cmdLine, IntPtr.Zero, IntPtr.Zero, false, flags, IntPtr.Zero, null, ref si, out pi)) {
            throw new Exception("CreateProcessW failed: " + Marshal.GetLastWin32Error());
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        return pi.dwProcessId;
    }
}
"@
"#;

        // Part A: CLI spawns BOTH a stray exec-proxy descendant (non-breakaway) AND a cold-started
        // browser (CREATE_BREAKAWAY_FROM_JOB), then exits naturally (exit 0) and drops ProcessTreeJob.
        // Assert: stray exec-proxy descendant is killed on Job close, while breakaway browser survives!
        let ps_normal = format!(
            "{win_spawn_cs}\n$proxy = Start-Process -FilePath 'cmd.exe' -ArgumentList '/C ping -n 30 127.0.0.1 >nul' -WindowStyle Hidden -PassThru\n$browserPid = [WinSpawn]::SpawnBreakaway('cmd.exe /C ping -n 30 127.0.0.1 >nul')\nWrite-Output \"$($proxy.Id),$browserPid\"\nexit 0\n"
        );
        let mut cmd_normal = Command::new("powershell");
        cmd_normal
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps_normal])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);

        let mut child_normal = cmd_normal.spawn().unwrap();
        let normal_parent_pid = child_normal.id().expect("normal parent pid");
        let job_normal = proc_control::ProcessTreeJob::create_and_assign(normal_parent_pid);
        assert!(job_normal.is_some(), "Job Object must attach to normal-exit CLI");

        let mut lines_normal = BufReader::new(child_normal.stdout.take().unwrap()).lines();
        let pids_a = tokio::time::timeout(Duration::from_secs(12), lines_normal.next_line())
            .await
            .expect("timed out waiting for Part A PIDs")
            .unwrap()
            .expect("expected Part A PIDs line");
        let parts_a: Vec<&str> = pids_a.trim().split(',').collect();
        assert_eq!(parts_a.len(), 2, "expected proxy,browser PIDs in Part A, got: {pids_a}");
        let stray_proxy_pid: u32 = parts_a[0].parse().expect("valid stray proxy PID");
        let browser_pid_a: u32 = parts_a[1].parse().expect("valid Part A browser PID");

        let status = tokio::time::timeout(Duration::from_secs(6), child_normal.wait())
            .await
            .expect("normal CLI should exit promptly")
            .unwrap();
        assert!(status.success(), "normal CLI should exit with code 0");

        // Drop the Job handle exactly as run_cli_task does upon normal exit.
        drop(job_normal);
        let mut stray_proxy_dead = false;
        for _ in 0..30 {
            if !proc_control::is_process_alive(stray_proxy_pid) {
                stray_proxy_dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let survived_normal_exit = proc_control::is_process_alive(browser_pid_a);
        let _ = proc_control::terminate_pid(browser_pid_a);
        assert!(
            stray_proxy_dead,
            "stray non-breakaway exec-proxy descendant (PID {stray_proxy_pid}) MUST be cleaned up on CLI exit"
        );
        assert!(
            survived_normal_exit,
            "breakaway cold-started browser (PID {browser_pid_a}) MUST survive CLI normal exit"
        );

        // Part B: CLI spawns BOTH a regular descendant (exec-proxy) AND a breakaway browser
        // (CREATE_BREAKAWAY_FROM_JOB). Explicit cancel / tray quit MUST kill CLI + exec-proxy
        // while keeping the breakaway browser alive.
        let ps_breakaway = format!(
            "{win_spawn_cs}\n$proxy = Start-Process -FilePath 'cmd.exe' -ArgumentList '/C ping -n 30 127.0.0.1 >nul' -WindowStyle Hidden -PassThru\n$browserPid = [WinSpawn]::SpawnBreakaway('cmd.exe /C ping -n 30 127.0.0.1 >nul')\nWrite-Output \"$($proxy.Id),$browserPid\"\nStart-Sleep -Seconds 30\n"
        );
        let mut cmd_cancel = Command::new("powershell");
        cmd_cancel
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps_breakaway])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .creation_flags(CREATE_NO_WINDOW);

        let mut child_cancel = cmd_cancel.spawn().unwrap();
        let cancel_parent_pid = child_cancel.id().expect("cancel parent pid");
        let job_cancel = proc_control::ProcessTreeJob::create_and_assign(cancel_parent_pid);
        assert!(job_cancel.is_some(), "Job Object must attach to cancellable CLI");

        let mut lines_cancel = BufReader::new(child_cancel.stdout.take().unwrap()).lines();
        let pids_line = tokio::time::timeout(Duration::from_secs(12), lines_cancel.next_line())
            .await
            .expect("timed out waiting for Part B PIDs")
            .unwrap()
            .expect("expected Part B PIDs line");
        let parts: Vec<&str> = pids_line.trim().split(',').collect();
        assert_eq!(parts.len(), 2, "expected proxy,browser PIDs, got: {pids_line}");
        let proxy_pid: u32 = parts[0].parse().expect("valid proxy PID");
        let browser_pid_b: u32 = parts[1].parse().expect("valid breakaway browser PID");
        assert!(proc_control::is_process_alive(proxy_pid));
        assert!(proc_control::is_process_alive(browser_pid_b));

        let (kill_tx, kill_rx) = oneshot::channel::<()>();
        let state = Arc::new(AppState::new());
        {
            let mut guard = state.cli_active.lock().await;
            *guard = Some(ActiveCliHandle {
                run_id: 2,
                pid: Some(cancel_parent_pid),
                kill_tx: Some(kill_tx),
                job: job_cancel,
            });
        }

        let runner = tokio::spawn(async move {
            tokio::select! {
                status = child_cancel.wait() => status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1),
                _ = kill_rx => {
                    let _ = child_cancel.kill().await;
                    let _ = child_cancel.wait().await;
                    -1
                }
            }
        });

        kill_managed_children_nonblocking(&state);
        let _ = tokio::time::timeout(Duration::from_secs(3), runner)
            .await
            .expect("cancelled CLI runner should exit promptly");

        let mut proxy_dead = false;
        for _ in 0..30 {
            if !proc_control::is_process_alive(proxy_pid) {
                proxy_dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let browser_survived_cancel = proc_control::is_process_alive(browser_pid_b);
        let _ = proc_control::terminate_pid(browser_pid_b);

        assert!(
            proxy_dead,
            "exec-proxy descendant (PID {proxy_pid}) MUST be terminated on CLI cancel/quit"
        );
        assert!(
            !proc_control::is_process_alive(cancel_parent_pid),
            "CLI parent (PID {cancel_parent_pid}) MUST be terminated"
        );
        assert!(
            browser_survived_cancel,
            "breakaway browser (PID {browser_pid_b}) MUST survive CLI cancel/quit"
        );
    }

    #[test]
    fn sse_frame_parser_handles_chunked_utf8_comments_and_multiline_data() {
        let mut parser = SseFrameParser::default();
        let part1 = b":keepalive\n\nid: 42\nevent: permission_pending\ndata: {\"title\":\"\xE5\x85\xB3";
        let part2 = b"\xE8\x81\x94\xE6\x96\x87\xE4\xBB\xB6\xE5\xA4\xB9\"}\ndata: line2\n\n";
        assert!(parser.push_chunk(part1).is_empty());
        let frames = parser.push_chunk(part2);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].id.as_deref(), Some("42"));
        assert_eq!(frames[0].event, "permission_pending");
        assert_eq!(frames[0].data, "{\"title\":\"关联文件夹\"}\nline2");
    }

    #[test]
    fn tray_tooltip_and_pending_count_extractors_work() {
        assert_eq!(format_tray_tooltip(0), "Gemini Bridge · Desktop Harness");
        assert_eq!(format_tray_tooltip(2), "Gemini Bridge · 2 条待人工审批");
        assert_eq!(
            extract_pending_count_from_sse("snapshot", r#"{"pending":[{"id":"a"},{"id":"b"}]}"#),
            Some(2)
        );
        assert_eq!(
            extract_pending_count_from_sse("permission_pending", r#"{"pending_count":3}"#),
            Some(3)
        );
    }
}
