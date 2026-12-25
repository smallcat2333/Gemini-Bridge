#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod appearance;
mod client_config;
mod single_instance;

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_LOG_LINES: usize = 300;

struct AppState {
    gateway_child: Mutex<Option<Child>>,
    gateway_pid: Mutex<Option<u32>>,
    cli_child: Mutex<Option<Child>>,
    logs: Mutex<VecDeque<String>>,
    http: reqwest::Client,
    minimize_to_tray: AtomicBool,
    is_exiting: AtomicBool,
}

impl AppState {
    fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(240))
            .build()
            .expect("failed to build reqwest client");
        Self {
            gateway_child: Mutex::new(None),
            gateway_pid: Mutex::new(None),
            cli_child: Mutex::new(None),
            logs: Mutex::new(VecDeque::with_capacity(MAX_LOG_LINES)),
            http,
            minimize_to_tray: AtomicBool::new(true),
            is_exiting: AtomicBool::new(false),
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
    let pid = check_gateway_alive(&state).await;
    Ok(EnvInfo {
        default_binary,
        default_workdir,
        gateway_running: pid.is_some(),
        gateway_pid: pid,
    })
}

async fn check_gateway_alive(state: &Arc<AppState>) -> Option<u32> {
    let mut child_guard = state.gateway_child.lock().await;
    if let Some(child) = child_guard.as_mut() {
        match child.try_wait() {
            Ok(Some(_)) => {
                *child_guard = None;
                *state.gateway_pid.lock().await = None;
                None
            }
            Ok(None) => *state.gateway_pid.lock().await,
            Err(_) => {
                *child_guard = None;
                *state.gateway_pid.lock().await = None;
                None
            }
        }
    } else {
        None
    }
}

#[tauri::command]
async fn gateway_status(state: State<'_, Arc<AppState>>) -> Result<GatewayProcStatus, String> {
    let pid = check_gateway_alive(&state).await;
    Ok(GatewayProcStatus {
        running: pid.is_some(),
        pid,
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
    if let Some(pid) = check_gateway_alive(&state).await {
        return Ok(GatewayProcStatus {
            running: true,
            pid: Some(pid),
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

    let start_msg = format!(
        "[harness] started gemini-bridge serve (pid={:?}) on {}:{} (cdp={}, headless={})",
        pid, args.host, args.port, args.cdp_port, args.headless
    );
    state.push_log(start_msg.clone()).await;
    let _ = app.emit("gateway-log", start_msg);

    Ok(GatewayProcStatus { running: true, pid })
}

#[tauri::command]
async fn stop_gateway(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<GatewayProcStatus, String> {
    let taken_child = {
        let mut guard = state.gateway_child.lock().await;
        guard.take()
    };
    let stopped_managed = if let Some(mut child) = taken_child {
        let _ = child.kill().await;
        let _ = child.wait().await;
        true
    } else {
        false
    };
    *state.gateway_pid.lock().await = None;

    // If the gateway was running externally (unmanaged), also terminate external gemini-bridge.exe
    // so clicking "强制停止" reliably frees port 14328 for a clean restart.
    #[cfg(windows)]
    if !stopped_managed {
        let mut kill_cmd = Command::new("taskkill");
        kill_cmd
            .args(["/F", "/IM", "gemini-bridge.exe"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = kill_cmd.status().await;
    }

    let msg = if stopped_managed {
        "[harness] stopped managed gemini-bridge serve process".to_string()
    } else {
        "[harness] terminated external gemini-bridge.exe process".to_string()
    };
    state.push_log(msg.clone()).await;
    let _ = app.emit("gateway-log", msg);

    Ok(GatewayProcStatus {
        running: false,
        pid: None,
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
        let mut guard = state.cli_child.lock().await;
        if let Some(mut old) = guard.take() {
            let _ = old.kill().await;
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

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    *state.cli_child.lock().await = Some(child);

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

    let taken_cli = {
        let mut guard = state.cli_child.lock().await;
        guard.take()
    };
    let exit_code = if let Some(mut c) = taken_cli {
        c.wait()
            .await
            .map(|s| s.code().unwrap_or(-1))
            .unwrap_or(-1)
    } else {
        -1
    };

    let _ = out_task.await;
    let _ = err_task.await;
    Ok(exit_code)
}

#[tauri::command]
async fn stop_cli_task(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let taken = {
        let mut guard = state.cli_child.lock().await;
        guard.take()
    };
    if let Some(mut c) = taken {
        let _ = c.kill().await;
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
    let gw = state
        .gateway_child
        .try_lock()
        .ok()
        .and_then(|mut g| g.take());
    if let Some(mut child) = gw {
        let _ = child.start_kill();
    }
    let cli = state.cli_child.try_lock().ok().and_then(|mut g| g.take());
    if let Some(mut child) = cli {
        let _ = child.start_kill();
    }
}

fn setup_system_tray(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let show_item = MenuItem::with_id(app, "tray_show", "显示主窗口", true, None::<&str>)?;
    let clients_item =
        MenuItem::with_id(app, "tray_clients", "打开客户端接入中心", true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let start_gw_item = MenuItem::with_id(app, "tray_start_gw", "启动网关", true, None::<&str>)?;
    let stop_gw_item = MenuItem::with_id(app, "tray_stop_gw", "停止网关", true, None::<&str>)?;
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
    let state_for_exit = Arc::clone(&state);
    let state_for_window = Arc::clone(&state);

    let app = tauri::Builder::default()
        .manage(state)
        .setup(move |app| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = appearance::apply(&window, true);
                let _ = appearance::refresh(&window);
            }
            if let Err(err) = setup_system_tray(app) {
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
            run_cli_task,
            stop_cli_task,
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
