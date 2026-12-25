use crate::error::BridgeError;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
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
    #[serde(rename = "User-Agent")]
    user_agent: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CdpHostKind {
    GeminiDesktop,
    Chrome,
    Edge,
    Chromium,
}

impl CdpHostKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::GeminiDesktop => "gemini_desktop",
            Self::Chrome => "chrome",
            Self::Edge => "edge",
            Self::Chromium => "chromium",
        }
    }

    pub fn short_label(&self) -> &'static str {
        match self {
            Self::GeminiDesktop => "Gemini.exe",
            Self::Chrome => "Chrome",
            Self::Edge => "Edge",
            Self::Chromium => "Chromium",
        }
    }

    pub fn is_gemini_desktop(&self) -> bool {
        matches!(self, Self::GeminiDesktop)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CdpHostInfo {
    pub kind: CdpHostKind,
    pub label: String,
    pub browser_version: String,
    pub process_name: Option<String>,
    pub pid: Option<u32>,
    pub headless: bool,
    #[serde(skip)]
    pub clean_user_agent: Option<String>,
}

impl Default for CdpHostInfo {
    fn default() -> Self {
        Self {
            kind: CdpHostKind::Chromium,
            label: "Chromium".to_string(),
            browser_version: "Chromium".to_string(),
            process_name: None,
            pid: None,
            headless: false,
            clean_user_agent: None,
        }
    }
}

fn detect_cdp_host(cdp_port: u16, info: &VersionInfo) -> CdpHostInfo {
    let owner = crate::probe::process::find_local_port_owner(cdp_port);
    let (pid, process_name, exe_path) = match owner {
        Some((p, name, path)) => (Some(p), Some(name), path),
        None => (None, None, None),
    };

    let browser_str = info.browser.as_deref().unwrap_or("Chromium").to_string();
    let raw_ua = info.user_agent.as_deref().unwrap_or("");
    let ua_lower = raw_ua.to_lowercase();
    let br_lower = browser_str.to_lowercase();
    let proc_lower = process_name.as_deref().unwrap_or("").to_lowercase();
    let path_lower = exe_path.as_deref().unwrap_or("").to_lowercase();
    let headless = raw_ua.contains("HeadlessChrome") || br_lower.contains("headless");
    let clean_user_agent = if raw_ua.contains("HeadlessChrome/") {
        Some(raw_ua.replace("HeadlessChrome/", "Chrome/"))
    } else {
        None
    };

    let kind = if proc_lower == "gemini.exe"
        || path_lower.contains("\\google\\gemini\\")
        || br_lower.contains("electron")
        || ua_lower.contains("electron")
        || ua_lower.contains("geminiwindows")
    {
        CdpHostKind::GeminiDesktop
    } else if proc_lower == "msedge.exe" || br_lower.contains("edg/") || ua_lower.contains("edg/") {
        CdpHostKind::Edge
    } else if proc_lower == "chrome.exe" || br_lower.starts_with("chrome/") || br_lower.contains("headlesschrome/") {
        CdpHostKind::Chrome
    } else {
        CdpHostKind::Chromium
    };

    CdpHostInfo {
        kind,
        label: kind.short_label().to_string(),
        browser_version: browser_str,
        process_name,
        pid,
        headless,
        clean_user_agent,
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TargetListItem {
    pub id: String,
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
    host_info: Arc<RwLock<CdpHostInfo>>,
    next_id: Arc<AtomicU64>,
    pub cdp_port: u16,
}

impl CdpBrowser {
    #[cfg(test)]
    pub fn new_offline(cdp_port: u16) -> Self {
        Self {
            conn: Arc::new(Mutex::new(None)),
            host_info: Arc::new(RwLock::new(CdpHostInfo::default())),
            next_id: Arc::new(AtomicU64::new(1)),
            cdp_port,
        }
    }

    /// Connect to an already-running Chrome/Edge CDP port, or launch a dedicated browser profile if needed.
    /// When `desired_headless` is `Some(want)` and an existing browser on `cdp_port` runs in the opposite
    /// window mode (headed vs headless), gracefully closes it via CDP `Browser.close` and relaunches.
    pub async fn connect_or_launch(
        cdp_port: u16,
        chrome_path: Option<&Path>,
        profile_dir: Option<&Path>,
        initial_url: Option<&str>,
        desired_headless: Option<bool>,
    ) -> Result<Self, BridgeError> {
        if let Ok(browser) = Self::connect(cdp_port).await {
            let host = browser.host_info();
            match desired_headless {
                Some(want_headless)
                    if !host.kind.is_gemini_desktop() && host.headless != want_headless =>
                {
                    info!(
                        "Existing {} on CDP port {} is in {} mode; switching to {} mode...",
                        host.label,
                        cdp_port,
                        if host.headless { "headless" } else { "headed" },
                        if want_headless { "headless" } else { "headed" }
                    );
                    browser.graceful_shutdown_for_mode_switch().await;
                }
                _ => return Ok(browser),
            }
        }

        let launch_headless = desired_headless.unwrap_or(false);
        let exe = resolve_browser_exe(chrome_path)?;
        let user_data_dir = resolve_profile_dir(profile_dir);
        std::fs::create_dir_all(&user_data_dir).map_err(|e| {
            BridgeError::Other(anyhow::anyhow!(
                "Failed to create Chrome profile dir {}: {e}",
                user_data_dir.display()
            ))
        })?;

        info!(
            "Launching Chromium ({}) for Gemini Web CDP on port {} (profile: {})",
            if launch_headless { "headless" } else { "headed" },
            cdp_port,
            user_data_dir.display()
        );

        spawn_detached_browser(&exe, cdp_port, &user_data_dir, initial_url, launch_headless)?;

        for _ in 0..45 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Ok(browser) = Self::connect(cdp_port).await {
                return Ok(browser);
            }
        }

        Err(BridgeError::DriverUnavailable(format!(
            "Timed out waiting for Chrome CDP on 127.0.0.1:{cdp_port}"
        )))
    }

    async fn graceful_shutdown_for_mode_switch(&self) {
        if let Ok(targets) = self.list_targets().await {
            for t in targets.into_iter().filter(|t| t.target_type == "page") {
                let _ = tokio::time::timeout(
                    Duration::from_millis(1200),
                    self.send_command(None, "Target.closeTarget", json!({ "targetId": t.id })),
                )
                .await;
            }
        }
        let _ = tokio::time::timeout(
            Duration::from_millis(1500),
            self.send_command(None, "Browser.close", json!({})),
        )
        .await;
        *self.conn.lock().await = None;

        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let still_up = tokio::time::timeout(
                Duration::from_millis(350),
                TcpStream::connect(("127.0.0.1", self.cdp_port)),
            )
            .await;
            if !matches!(still_up, Ok(Ok(_))) {
                break;
            }
        }
        // Brief settle window so Windows releases Chrome's user-data-dir SingletonLock cleanly.
        tokio::time::sleep(Duration::from_millis(350)).await;
    }

    /// Connect directly to an active Chrome/Edge/Gemini.exe CDP port.
    pub async fn connect(cdp_port: u16) -> Result<Self, BridgeError> {
        let (initial, host) = Self::open_connection(cdp_port).await?;
        Ok(Self {
            conn: Arc::new(Mutex::new(Some(initial))),
            host_info: Arc::new(RwLock::new(host)),
            next_id: Arc::new(AtomicU64::new(1)),
            cdp_port,
        })
    }

    #[cfg(test)]
    pub(crate) fn dummy_for_test() -> Self {
        Self {
            conn: Arc::new(Mutex::new(None)),
            host_info: Arc::new(RwLock::new(CdpHostInfo::default())),
            next_id: Arc::new(AtomicU64::new(1)),
            cdp_port: 0,
        }
    }

    pub fn host_info(&self) -> CdpHostInfo {
        self.host_info
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn is_headless(&self) -> bool {
        self.host_info().headless
    }

    async fn open_connection(cdp_port: u16) -> Result<(Arc<CdpConn>, CdpHostInfo), BridgeError> {
        let info: VersionInfo = cdp_http_get_json(cdp_port, "/json/version").await?;
        let ws_url = info
            .websocket_debugger_url
            .as_deref()
            .ok_or_else(|| {
                BridgeError::DriverUnavailable(
                    "CDP /json/version missing webSocketDebuggerUrl".into(),
                )
            })?
            .to_string();
        let host = detect_cdp_host(cdp_port, &info);

        info!(
            "Connected to {} CDP ({}, headless={}, proc={:?}, pid={:?}) at {}",
            host.label,
            host.browser_version,
            host.headless,
            host.process_name,
            host.pid,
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

        Ok((Arc::new(CdpConn { tx, pending, alive }), host))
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
        let (fresh, host) = Self::open_connection(self.cdp_port).await?;
        if let Ok(mut h) = self.host_info.write() {
            *h = host;
        }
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

    async fn configure_tab_for_headless(&self, tab: &CdpTab) {
        let host = self.host_info();
        if !host.headless {
            return;
        }
        // Guarantee a full 1440x900 desktop viewport on background headless tabs so Gemini Web
        // renders desktop controls (Task mode switch, model menu, send button) reliably.
        let _ = tab
            .call(
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": 1440,
                    "height": 900,
                    "deviceScaleFactor": 1,
                    "mobile": false
                }),
            )
            .await;
        if let Some(clean_ua) = host.clean_user_agent {
            let _ = tab
                .call(
                    "Emulation.setUserAgentOverride",
                    json!({ "userAgent": clean_ua }),
                )
                .await;
        }
    }

    /// Attach a flattened CDP session to an already-existing page target.
    pub async fn attach_tab(&self, target_id: &str) -> Result<CdpTab, BridgeError> {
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

        let tab = CdpTab {
            browser: self.clone(),
            target_id: target_id.to_string(),
            session_id,
        };
        // Emulate page focus on background tabs so Quill/Angular contenteditable editors
        // accept `el.focus()` and `Input.insertText` without stealing OS window focus.
        let _ = tab
            .call(
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": true }),
            )
            .await;
        self.configure_tab_for_headless(&tab).await;
        Ok(tab)
    }

    /// Create a new background tab navigated to `url` and attach a flattened CDP session to it.
    pub async fn create_tab(&self, url: &str) -> Result<CdpTab, BridgeError> {
        let is_headless = self.is_headless();
        let initial_target_url = if is_headless { "about:blank" } else { url };
        let created = self
            .send_command(
                None,
                "Target.createTarget",
                json!({
                    "url": initial_target_url,
                    "background": true
                }),
            )
            .await?;

        let target_id = created
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| BridgeError::CaptureFailed("Target.createTarget missing targetId".into()))?
            .to_string();

        let tab = self.attach_tab(&target_id).await?;
        if is_headless && url != "about:blank" {
            let _ = tab.navigate(url).await;
        }
        Ok(tab)
    }

    pub async fn close_tab(&self, target_id: &str) {
        let _ = self
            .send_command(None, "Target.closeTarget", json!({ "targetId": target_id }))
            .await;
    }

    /// Bring an existing Gemini/Google login tab to the foreground (unminimizing if needed), or open a visible tab.
    pub async fn focus_or_open_page(&self, fallback_url: &str) -> Result<String, BridgeError> {
        if self.is_headless() {
            return Err(BridgeError::DriverUnavailable(
                "当前 Chrome 处于无头模式 (Headless)，没有可见窗口；如需登录或查看页面，请在顶栏切换为「有头模式」。".into(),
            ));
        }
        let restore_window = |target_id: String| {
            let browser = self.clone();
            async move {
                if let Ok(win) = browser
                    .send_command(
                        None,
                        "Browser.getWindowForTarget",
                        json!({ "targetId": target_id }),
                    )
                    .await
                {
                    if let Some(wid) = win.get("windowId").and_then(|v| v.as_i64()) {
                        let state = win
                            .pointer("/bounds/windowState")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if state == "minimized" {
                            let _ = browser
                                .send_command(
                                    None,
                                    "Browser.setWindowBounds",
                                    json!({
                                        "windowId": wid,
                                        "bounds": { "windowState": "normal" }
                                    }),
                                )
                                .await;
                        }
                    }
                }
            }
        };

        if let Ok(targets) = self.list_targets().await {
            if let Some(t) = targets.into_iter().find(|t| {
                t.target_type == "page"
                    && (t.url.contains("gemini.google.com") || t.url.contains("accounts.google.com"))
            }) {
                restore_window(t.id.clone()).await;
                let _ = self
                    .send_command(None, "Target.activateTarget", json!({ "targetId": t.id }))
                    .await;
                return Ok(t.url);
            }
        }

        let created = self
            .send_command(
                None,
                "Target.createTarget",
                json!({
                    "url": fallback_url,
                    "background": false
                }),
            )
            .await?;
        if let Some(tid) = created.get("targetId").and_then(|v| v.as_str()) {
            restore_window(tid.to_string()).await;
            let _ = self
                .send_command(None, "Target.activateTarget", json!({ "targetId": tid }))
                .await;
        }
        Ok(fallback_url.to_string())
    }
}

#[derive(Clone)]
pub struct CdpTab {
    browser: CdpBrowser,
    pub target_id: String,
    pub session_id: String,
}

impl CdpTab {
    #[cfg(test)]
    pub(crate) fn dummy_for_test(target_id: &str) -> Self {
        Self {
            browser: CdpBrowser::dummy_for_test(),
            target_id: target_id.to_string(),
            session_id: "sess-cdp-test".to_string(),
        }
    }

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

    /// Dispatch a trusted native Enter keypress via CDP `Input.dispatchKeyEvent`.
    pub async fn press_enter(&self) -> Result<(), BridgeError> {
        let _ = self
            .call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "rawKeyDown",
                    "key": "Enter",
                    "code": "Enter",
                    "windowsVirtualKeyCode": 13,
                    "nativeVirtualKeyCode": 13,
                    "text": "\r",
                    "unmodifiedText": "\r"
                }),
            )
            .await?;
        let _ = self
            .call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": "Enter",
                    "code": "Enter",
                    "windowsVirtualKeyCode": 13,
                    "nativeVirtualKeyCode": 13
                }),
            )
            .await?;
        Ok(())
    }

    /// Dispatch a trusted native left-click at viewport coordinates `(x, y)`.
    pub async fn click_point(&self, x: f64, y: f64) -> Result<(), BridgeError> {
        let _ = self
            .call(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mousePressed",
                    "x": x,
                    "y": y,
                    "button": "left",
                    "clickCount": 1
                }),
            )
            .await?;
        let _ = self
            .call(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseReleased",
                    "x": x,
                    "y": y,
                    "button": "left",
                    "clickCount": 1
                }),
            )
            .await?;
        Ok(())
    }

    /// Upload a single local file path to a matching `<input type="file">` element via CDP.
    #[allow(dead_code)]
    pub async fn set_file_input(&self, selector: &str, file_path: &Path) -> Result<(), BridgeError> {
        self.set_file_inputs(selector, &[file_path.to_path_buf()])
            .await
    }

    /// Upload one or more local file paths to a matching `<input type="file">` element via CDP.
    pub async fn set_file_inputs(
        &self,
        selector: &str,
        file_paths: &[PathBuf],
    ) -> Result<(), BridgeError> {
        if file_paths.is_empty() {
            return Ok(());
        }
        let mut files = Vec::with_capacity(file_paths.len());
        for p in file_paths {
            if !p.is_file() {
                return Err(BridgeError::CaptureFailed(format!(
                    "Attachment file not found on disk: {}",
                    p.display()
                )));
            }
            files.push(p.to_string_lossy().to_string());
        }

        let doc = self.call("DOM.getDocument", json!({ "depth": 1 })).await?;
        let root_node_id = doc
            .pointer("/root/nodeId")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| {
                BridgeError::CaptureFailed("DOM.getDocument missing root nodeId".into())
            })?;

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
                "files": files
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

#[cfg(windows)]
const WIN_CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const WIN_CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

#[cfg(windows)]
fn browser_creation_flags(launch_headless: bool, breakaway_from_job: bool) -> u32 {
    let mut flags = 0u32;
    if launch_headless {
        flags |= WIN_CREATE_NO_WINDOW;
    }
    if breakaway_from_job {
        flags |= WIN_CREATE_BREAKAWAY_FROM_JOB;
    }
    flags
}

fn build_browser_command(
    exe: &Path,
    cdp_port: u16,
    user_data_dir: &Path,
    initial_url: Option<&str>,
    launch_headless: bool,
    #[cfg(windows)] breakaway_from_job: bool,
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg(format!("--remote-debugging-port={cdp_port}"))
        .arg(format!("--user-data-dir={}", user_data_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-mode")
        .arg("--disable-background-timer-throttling")
        .arg("--disable-renderer-backgrounding")
        .arg("--disable-backgrounding-occluded-windows")
        .arg("--disable-ipc-flooding-protection");
    if launch_headless {
        cmd.arg("--headless=new")
            .arg("--window-size=1440,900")
            .arg("--mute-audio")
            .arg("about:blank");
    } else if let Some(url) = initial_url {
        cmd.arg(url);
    }
    #[cfg(windows)]
    {
        let flags = browser_creation_flags(launch_headless, breakaway_from_job);
        if flags != 0 {
            cmd.creation_flags(flags);
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// Launch Chromium/Edge detached from any parent CLI Job Object so the browser window
/// (for interactive login or shared gateway reuse) survives CLI exit or cancellation.
fn spawn_detached_browser(
    exe: &Path,
    cdp_port: u16,
    user_data_dir: &Path,
    initial_url: Option<&str>,
    launch_headless: bool,
) -> Result<(), BridgeError> {
    #[cfg(windows)]
    let res = match build_browser_command(
        exe,
        cdp_port,
        user_data_dir,
        initial_url,
        launch_headless,
        true,
    )
    .spawn()
    {
        Ok(child) => Ok(child),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            debug!(
                "CREATE_BREAKAWAY_FROM_JOB denied for {}; retrying browser launch without breakaway",
                exe.display()
            );
            build_browser_command(
                exe,
                cdp_port,
                user_data_dir,
                initial_url,
                launch_headless,
                false,
            )
            .spawn()
        }
        Err(e) => Err(e),
    };

    #[cfg(not(windows))]
    let res = build_browser_command(exe, cdp_port, user_data_dir, initial_url, launch_headless)
        .spawn();

    res.map(|_| ()).map_err(|e| {
        BridgeError::DriverUnavailable(format!("Failed to launch browser {}: {e}", exe.display()))
    })
}

fn resolve_profile_dir(override_dir: Option<&Path>) -> PathBuf {
    if let Some(p) = override_dir {
        return p.to_path_buf();
    }
    if let Ok(custom_dir) = std::env::var("GEMINI_BRIDGE_PROFILE_DIR") {
        let trimmed = custom_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local_app_data)
            .join("gemini-bridge")
            .join("chrome-profile");
    }
    std::env::temp_dir().join("gemini-bridge-chrome-profile")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn detect_cdp_host_recognizes_headless_chrome_and_sanitizes_ua() {
        let info = VersionInfo {
            websocket_debugger_url: Some("ws://127.0.0.1:19222/devtools/browser/abc".into()),
            browser: Some("Chrome/132.0.6834.160".into()),
            user_agent: Some(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/132.0.6834.160 Safari/537.36"
                    .into(),
            ),
        };
        let host = detect_cdp_host(65531, &info);
        assert!(host.headless);
        assert_eq!(host.kind, CdpHostKind::Chrome);
        let clean = host.clean_user_agent.expect("clean_user_agent");
        assert!(!clean.contains("HeadlessChrome"));
        assert!(clean.contains("Chrome/132.0.6834.160"));
    }

    #[test]
    fn detect_cdp_host_recognizes_headed_chrome() {
        let info = VersionInfo {
            websocket_debugger_url: Some("ws://127.0.0.1:19222/devtools/browser/abc".into()),
            browser: Some("Chrome/132.0.6834.160".into()),
            user_agent: Some(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.6834.160 Safari/537.36"
                    .into(),
            ),
        };
        let host = detect_cdp_host(65531, &info);
        assert!(!host.headless);
        assert!(host.clean_user_agent.is_none());
    }

    #[test]
    fn cli_parses_headless_flag_for_serve_and_run() {
        let cli_serve = Cli::try_parse_from(["gemini-bridge", "serve", "--headless"]).unwrap();
        match cli_serve.command {
            Commands::Serve(args) => assert!(args.headless),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli_run =
            Cli::try_parse_from(["gemini-bridge", "run", "--headless", "--prompt", "hi"]).unwrap();
        match cli_run.command {
            Commands::Run(args) => assert!(args.headless),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn browser_creation_flags_set_breakaway_and_preserve_headed_window() {
        assert_eq!(
            browser_creation_flags(false, true),
            WIN_CREATE_BREAKAWAY_FROM_JOB
        );
        assert_eq!(
            browser_creation_flags(true, true),
            WIN_CREATE_NO_WINDOW | WIN_CREATE_BREAKAWAY_FROM_JOB
        );
        assert_eq!(browser_creation_flags(false, false), 0);
        assert_eq!(browser_creation_flags(true, false), WIN_CREATE_NO_WINDOW);
    }
}
