use crate::error::BridgeError;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

#[derive(Debug, Deserialize)]
struct VersionInfo {
    #[serde(rename = "webSocketDebuggerUrl")]
    websocket_debugger_url: Option<String>,
    #[serde(rename = "Browser")]
    browser: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TargetListItem {
    #[serde(rename = "type")]
    pub target_type: String,
    pub url: String,
}

/// Minimal loopback HTTP GET helper over TcpStream for Chrome CDP `/json/*` endpoints.
async fn cdp_http_get_json<T: for<'de> Deserialize<'de>>(
    port: u16,
    path: &str,
) -> Result<T, BridgeError> {
    let mut stream = tokio::time::timeout(
        Duration::from_secs(3),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .map_err(|_| BridgeError::DriverUnavailable(format!("CDP connect timeout on port {port}")))?
    .map_err(|e| BridgeError::DriverUnavailable(format!("CDP connect failed on port {port}: {e}")))?;

    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| BridgeError::DriverUnavailable(format!("CDP HTTP write failed: {e}")))?;

    // Chrome's DevTools HTTP server ignores `Connection: close` and keeps the
    // socket alive, so `read_to_end` would always hit the timeout and discard
    // the (valid) JSON already received. Read by Content-Length instead.
    let mut raw = Vec::with_capacity(4096);
    let mut buf = [0u8; 4096];
    let body_start = loop {
        let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
            .await
            .map_err(|_| BridgeError::DriverUnavailable("CDP HTTP read timeout".into()))?
            .map_err(|e| BridgeError::DriverUnavailable(format!("CDP HTTP read failed: {e}")))?;
        if n == 0 {
            break find_header_end(&raw);
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(start) = find_header_end(&raw) {
            if let Some(len) = content_length(&raw[..start]) {
                if raw.len() >= start + len {
                    break Some(start);
                }
            } else if is_chunked(&raw[..start]) && raw.ends_with(b"\r\n0\r\n\r\n") {
                break Some(start);
            }
        }
    };

    let text = String::from_utf8_lossy(&raw);
    let body = body_start
        .and_then(|start| text.get(start..))
        .ok_or_else(|| BridgeError::DriverUnavailable("Malformed CDP HTTP response".into()))?;
    let body = if is_chunked(&text.as_bytes()[..body_start.unwrap_or(0)]) {
        decode_chunked_body(body)
    } else if let Some(len) = body_start.and_then(|s| content_length(&raw[..s])) {
        body[..len.min(body.len())].to_string()
    } else {
        body.to_string()
    };

    serde_json::from_str::<T>(body.trim())
        .map_err(|e| BridgeError::DriverUnavailable(format!("Invalid CDP JSON from {path}: {e}")))
}

fn find_header_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn header_value(headers: &[u8], name: &str) -> Option<String> {
    let text = String::from_utf8_lossy(headers);
    text.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_string())
    })
}

fn content_length(headers: &[u8]) -> Option<usize> {
    header_value(headers, "content-length").and_then(|v| v.parse().ok())
}

fn is_chunked(headers: &[u8]) -> bool {
    header_value(headers, "transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false)
}

fn decode_chunked_body(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    loop {
        let Some(nl) = rest.find("\r\n") else { break };
        let Ok(size) = usize::from_str_radix(rest[..nl].trim(), 16) else {
            break;
        };
        if size == 0 {
            break;
        }
        rest = &rest[nl + 2..];
        let take = size.min(rest.len());
        out.push_str(&rest[..take]);
        rest = &rest[take..];
        rest = rest.strip_prefix("\r\n").unwrap_or(rest);
    }
    out
}

/// Active browser-level WebSocket connection state.
struct CdpConn {
    tx: mpsc::UnboundedSender<Message>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, BridgeError>>>>>,
    alive: Arc<std::sync::atomic::AtomicBool>,
}

/// Multiplexed browser-level Chrome DevTools Protocol client.
/// One WebSocket connection drives multiple isolated tabs via CDP `flatten: true` session IDs,
/// and automatically reconnects if the underlying browser WebSocket drops.
#[derive(Clone)]
pub struct CdpBrowser {
    conn: Arc<Mutex<Option<Arc<CdpConn>>>>,
    next_id: Arc<AtomicU64>,
    pub cdp_port: u16,
}

impl CdpBrowser {
    /// Connect to an already-running Chrome/Edge CDP port, or launch a dedicated browser profile if needed.
    pub async fn connect_or_launch(
        cdp_port: u16,
        chrome_path: Option<&Path>,
        profile_dir: Option<&Path>,
        initial_url: Option<&str>,
    ) -> Result<Self, BridgeError> {
        if let Ok(browser) = Self::connect(cdp_port).await {
            return Ok(browser);
        }

        let exe = resolve_browser_exe(chrome_path)?;
        let user_data_dir = resolve_profile_dir(profile_dir);
        std::fs::create_dir_all(&user_data_dir).map_err(|e| {
            BridgeError::Other(anyhow::anyhow!(
                "Failed to create Chrome profile dir {}: {e}",
                user_data_dir.display()
            ))
        })?;

        info!(
            "Launching Chromium for Gemini Web CDP on port {} (profile: {})",
            cdp_port,
            user_data_dir.display()
        );

        let mut cmd = tokio::process::Command::new(&exe);
        cmd.arg(format!("--remote-debugging-port={cdp_port}"))
            .arg(format!("--user-data-dir={}", user_data_dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check");
        if let Some(url) = initial_url {
            cmd.arg(url);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                BridgeError::DriverUnavailable(format!(
                    "Failed to launch browser {}: {e}",
                    exe.display()
                ))
            })?;

        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Ok(browser) = Self::connect(cdp_port).await {
                return Ok(browser);
            }
        }

        Err(BridgeError::DriverUnavailable(format!(
            "Timed out waiting for Chrome CDP on 127.0.0.1:{cdp_port}"
        )))
    }

    /// Connect directly to an active Chrome CDP port.
    pub async fn connect(cdp_port: u16) -> Result<Self, BridgeError> {
        let initial = Self::open_connection(cdp_port).await?;
        Ok(Self {
            conn: Arc::new(Mutex::new(Some(initial))),
            next_id: Arc::new(AtomicU64::new(1)),
            cdp_port,
        })
    }

    async fn open_connection(cdp_port: u16) -> Result<Arc<CdpConn>, BridgeError> {
        let info: VersionInfo = cdp_http_get_json(cdp_port, "/json/version").await?;
        let ws_url = info.websocket_debugger_url.ok_or_else(|| {
            BridgeError::DriverUnavailable("CDP /json/version missing webSocketDebuggerUrl".into())
        })?;

        info!(
            "Connected to Chrome CDP ({}) at {}",
            info.browser.as_deref().unwrap_or("Chromium"),
            ws_url
        );

        let (ws_stream, _) = tokio::time::timeout(
            Duration::from_secs(5),
            tokio_tungstenite::connect_async(&ws_url),
        )
        .await
        .map_err(|_| BridgeError::DriverUnavailable("CDP WebSocket connect timed out".into()))?
        .map_err(|e| {
            BridgeError::DriverUnavailable(format!("CDP WebSocket connect failed: {e}"))
        })?;

        let (mut ws_sink, mut ws_read) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, BridgeError>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));

        let alive_writer = Arc::clone(&alive);
        let pending_writer = Arc::clone(&pending);
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if let Err(e) = ws_sink.send(msg).await {
                    warn!("CDP WebSocket write loop ended: {e}");
                    break;
                }
            }
            alive_writer.store(false, Ordering::SeqCst);
            let mut map = pending_writer.lock().await;
            for (_, reply_tx) in map.drain() {
                let _ = reply_tx.send(Err(BridgeError::DriverUnavailable(
                    "CDP WebSocket write loop closed".into(),
                )));
            }
        });

        let pending_reader = Arc::clone(&pending);
        let alive_reader = Arc::clone(&alive);
        let pong_tx = tx.clone();
        tokio::spawn(async move {
            while let Some(msg_res) = ws_read.next().await {
                match msg_res {
                    Ok(Message::Text(text)) => {
                        if let Ok(val) = serde_json::from_str::<Value>(&text) {
                            if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                                let tx_opt = {
                                    let mut map = pending_reader.lock().await;
                                    map.remove(&id)
                                };
                                if let Some(reply_tx) = tx_opt {
                                    if let Some(err) = val.get("error") {
                                        let msg = err
                                            .get("message")
                                            .and_then(|m| m.as_str())
                                            .unwrap_or("Unknown CDP error");
                                        let _ = reply_tx.send(Err(BridgeError::CaptureFailed(
                                            format!("CDP error: {msg}"),
                                        )));
                                    } else {
                                        let result =
                                            val.get("result").cloned().unwrap_or(Value::Null);
                                        let _ = reply_tx.send(Ok(result));
                                    }
                                }
                            }
                        }
                    }
                    Ok(Message::Ping(data)) => {
                        let _ = pong_tx.send(Message::Pong(data));
                    }
                    Ok(Message::Close(_)) => {
                        warn!("CDP WebSocket closed by browser");
                        break;
                    }
                    Err(e) => {
                        warn!("CDP WebSocket read error: {e}");
                        break;
                    }
                    _ => {}
                }
            }

            alive_reader.store(false, Ordering::SeqCst);
            let mut map = pending_reader.lock().await;
            for (_, tx) in map.drain() {
                let _ = tx.send(Err(BridgeError::DriverUnavailable(
                    "CDP WebSocket disconnected".into(),
                )));
            }
        });

        Ok(Arc::new(CdpConn { tx, pending, alive }))
    }

    async fn ensure_conn(&self) -> Result<Arc<CdpConn>, BridgeError> {
        let mut guard = self.conn.lock().await;
        if let Some(existing) = guard.as_ref() {
            if existing.alive.load(Ordering::SeqCst) && !existing.tx.is_closed() {
                return Ok(Arc::clone(existing));
            }
        }
        warn!(
            "CDP WebSocket inactive on port {}; reconnecting automatically...",
            self.cdp_port
        );
        let fresh = Self::open_connection(self.cdp_port).await?;
        *guard = Some(Arc::clone(&fresh));
        Ok(fresh)
    }

    async fn invalidate_conn(&self, failed: &Arc<CdpConn>) {
        failed.alive.store(false, Ordering::SeqCst);
        let mut guard = self.conn.lock().await;
        if let Some(cur) = guard.as_ref() {
            if Arc::ptr_eq(cur, failed) {
                *guard = None;
            }
        }
    }

    pub async fn list_targets(&self) -> Result<Vec<TargetListItem>, BridgeError> {
        cdp_http_get_json(self.cdp_port, "/json/list").await
    }

    pub async fn send_command(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, BridgeError> {
        // Browser-level commands (session_id == None) can transparently retry once after reconnect.
        // Tab-scoped commands cannot reuse old flattened session IDs across a new browser socket.
        let max_attempts = if session_id.is_none() { 2 } else { 1 };
        let mut last_err = None;

        for attempt in 0..max_attempts {
            let conn = self.ensure_conn().await?;
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let mut req = json!({
                "id": id,
                "method": method,
                "params": params,
            });
            if let Some(sid) = session_id {
                req["sessionId"] = Value::String(sid.to_string());
            }

            let (resp_tx, resp_rx) = oneshot::channel();
            {
                let mut map = conn.pending.lock().await;
                map.insert(id, resp_tx);
            }

            let payload = serde_json::to_string(&req).map_err(|e| BridgeError::Other(e.into()))?;
            debug!("CDP -> {method} (id={id}, sid={session_id:?})");
            if conn.tx.send(Message::Text(payload)).is_err() {
                {
                    let mut map = conn.pending.lock().await;
                    map.remove(&id);
                }
                self.invalidate_conn(&conn).await;
                last_err = Some(BridgeError::DriverUnavailable(
                    "CDP WebSocket channel closed".to_string(),
                ));
                if attempt + 1 < max_attempts {
                    continue;
                }
                break;
            }

            match tokio::time::timeout(Duration::from_secs(30), resp_rx).await {
                Ok(Ok(Ok(val))) => return Ok(val),
                Ok(Ok(Err(err))) => {
                    let is_disconnected = matches!(err, BridgeError::DriverUnavailable(_));
                    if is_disconnected {
                        self.invalidate_conn(&conn).await;
                    }
                    last_err = Some(err);
                    if is_disconnected && attempt + 1 < max_attempts {
                        continue;
                    }
                    break;
                }
                Ok(Err(_)) => {
                    self.invalidate_conn(&conn).await;
                    last_err = Some(BridgeError::DriverUnavailable(
                        "CDP response channel dropped".into(),
                    ));
                    if attempt + 1 < max_attempts {
                        continue;
                    }
                    break;
                }
                Err(_) => {
                    let mut map = conn.pending.lock().await;
                    map.remove(&id);
                    return Err(BridgeError::Timeout(format!(
                        "CDP command timed out: {method}"
                    )));
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            BridgeError::DriverUnavailable("CDP command failed after reconnect".into())
        }))
    }

    /// Create a new background tab navigated to `url` and attach a flattened CDP session to it.
    pub async fn create_tab(&self, url: &str) -> Result<CdpTab, BridgeError> {
        let created = self
            .send_command(
                None,
                "Target.createTarget",
                json!({
                    "url": url,
                    "background": true
                }),
            )
            .await?;

        let target_id = created
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| BridgeError::CaptureFailed("Target.createTarget missing targetId".into()))?
            .to_string();

        let attached = self
            .send_command(
                None,
                "Target.attachToTarget",
                json!({
                    "targetId": target_id,
                    "flatten": true
                }),
            )
            .await?;

        let session_id = attached
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                BridgeError::CaptureFailed("Target.attachToTarget missing sessionId".into())
            })?
            .to_string();

        // Keep Page/Runtime event domains disabled: Runtime.evaluate and Input.insertText
        // work without subscribing to noisy SPA console/frame events that can destabilize WS.
        Ok(CdpTab {
            browser: self.clone(),
            target_id,
            session_id,
        })
    }

    pub async fn close_tab(&self, target_id: &str) {
        let _ = self
            .send_command(None, "Target.closeTarget", json!({ "targetId": target_id }))
            .await;
    }
}

#[derive(Clone)]
pub struct CdpTab {
    browser: CdpBrowser,
    pub target_id: String,
    pub session_id: String,
}

impl CdpTab {
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, BridgeError> {
        self.browser
            .send_command(Some(&self.session_id), method, params)
            .await
    }

    #[allow(dead_code)]
    pub async fn navigate(&self, url: &str) -> Result<(), BridgeError> {
        self.call("Page.navigate", json!({ "url": url })).await?;
        Ok(())
    }

    /// Evaluate a JS expression (supports async/Promise) and return its JSON value.
    pub async fn eval_json(&self, expression: &str) -> Result<Value, BridgeError> {
        let res = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "awaitPromise": true,
                    "returnByValue": true
                }),
            )
            .await?;

        if let Some(exc) = res.get("exceptionDetails") {
            let desc = exc
                .pointer("/exception/description")
                .or_else(|| exc.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("JS evaluation exception");
            return Err(BridgeError::CaptureFailed(format!("DOM eval error: {desc}")));
        }

        Ok(res
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn insert_text(&self, text: &str) -> Result<(), BridgeError> {
        self.call("Input.insertText", json!({ "text": text }))
            .await?;
        Ok(())
    }

    /// Upload a local file path to a matching `<input type="file">` element via CDP.
    pub async fn set_file_input(&self, selector: &str, file_path: &Path) -> Result<(), BridgeError> {
        let doc = self.call("DOM.getDocument", json!({ "depth": 1 })).await?;
        let root_node_id = doc
            .pointer("/root/nodeId")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| BridgeError::CaptureFailed("DOM.getDocument missing root nodeId".into()))?;

        let query = self
            .call(
                "DOM.querySelector",
                json!({
                    "nodeId": root_node_id,
                    "selector": selector
                }),
            )
            .await?;

        let node_id = query
            .get("nodeId")
            .and_then(|v| v.as_i64())
            .filter(|&id| id > 0)
            .ok_or_else(|| {
                BridgeError::CaptureFailed(format!("File input not found for selector: {selector}"))
            })?;

        self.call(
            "DOM.setFileInputFiles",
            json!({
                "nodeId": node_id,
                "files": [file_path.to_string_lossy().to_string()]
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn close(&self) {
        self.browser.close_tab(&self.target_id).await;
    }
}

fn resolve_browser_exe(override_path: Option<&Path>) -> Result<PathBuf, BridgeError> {
    if let Some(p) = override_path {
        if p.exists() {
            return Ok(p.to_path_buf());
        }
        return Err(BridgeError::DriverUnavailable(format!(
            "Configured browser executable not found: {}",
            p.display()
        )));
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"] {
        if let Ok(base) = std::env::var(env_key) {
            let b = PathBuf::from(base);
            candidates.push(b.join("Google\\Chrome\\Application\\chrome.exe"));
            candidates.push(b.join("Microsoft\\Edge\\Application\\msedge.exe"));
        }
    }

    for candidate in candidates {
        if candidate.exists() {
            return Ok(candidate);
        }
    }

    Err(BridgeError::DriverUnavailable(
        "Could not locate Chrome or Edge executable; pass --chrome-path explicitly".into(),
    ))
}

fn resolve_profile_dir(override_dir: Option<&Path>) -> PathBuf {
    if let Some(p) = override_dir {
        return p.to_path_buf();
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local_app_data)
            .join("gemini-bridge")
            .join("chrome-profile");
    }
    std::env::temp_dir().join("gemini-bridge-chrome-profile")
}
