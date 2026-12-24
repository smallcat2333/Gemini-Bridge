#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod appearance;

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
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
        "[harness] started gemini-bridge serve (pid={:?}) on {}:{} (cdp={})",
        pid, args.host, args.port, args.cdp_port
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
    let mut stopped_managed = false;
    {
        let mut guard = state.gateway_child.lock().await;
        if let Some(mut child) = guard.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stopped_managed = true;
        }
    }
    *state.gateway_pid.lock().await = None;

    // If the gateway was running externally (unmanaged), also terminate external gemini-bridge.exe
    // so clicking "停止" reliably frees port 14328 for a clean restart.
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

    let exit_code = {
        let mut guard = state.cli_child.lock().await;
        if let Some(mut c) = guard.take() {
            c.wait()
                .await
                .map(|s| s.code().unwrap_or(-1))
                .unwrap_or(-1)
        } else {
            -1
        }
    };

    let _ = out_task.await;
    let _ = err_task.await;
    Ok(exit_code)
}

#[tauri::command]
async fn stop_cli_task(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let mut guard = state.cli_child.lock().await;
    if let Some(mut c) = guard.take() {
        let _ = c.kill().await;
    }
    Ok(())
}

fn main() {
    let state = Arc::new(AppState::new());
    let state_for_exit = Arc::clone(&state);

    let app = tauri::Builder::default()
        .manage(state)
        .setup(|app| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = appearance::apply(&window, true);
                let _ = appearance::refresh(&window);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_env_info,
            gateway_status,
            get_gateway_logs,
            clear_gateway_logs,
            start_gateway,
            stop_gateway,
            gateway_http,
            run_cli_task,
            stop_cli_task,
            appearance::set_window_glass,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Gemini Bridge Harness");

    app.run(move |_app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            // Ensure managed child processes are terminated cleanly when the desktop window closes.
            if let Ok(mut guard) = state_for_exit.gateway_child.try_lock() {
                if let Some(mut child) = guard.take() {
                    let _ = child.start_kill();
                }
            }
            if let Ok(mut guard) = state_for_exit.cli_child.try_lock() {
                if let Some(mut child) = guard.take() {
                    let _ = child.start_kill();
                }
            }
        }
    });
}
