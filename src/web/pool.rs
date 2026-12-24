use crate::error::BridgeError;
use crate::web::cdp_client::{CdpBrowser, CdpTab};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};
use tracing::{debug, info, warn};
use uuid::Uuid;

pub const SUPPORTED_MODELS: &[(&str, &str)] = &[
    ("gemini-web-auto", "Keep current Gemini Web model selection"),
    ("gemini-4-helium", "Gemini 4 Helium / Fast"),
    ("gemini-4-neon", "Gemini 4 Neon / Thinking / Pro"),
    ("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
    ("gemini-4-carbon", "Gemini 4 Carbon / Ultra / Coding"),
];

#[derive(Debug, Clone)]
pub struct WebPoolConfig {
    pub cdp_port: u16,
    pub chrome_path: Option<PathBuf>,
    pub profile_dir: Option<PathBuf>,
    /// Optional explicit Gemini Web entry URL (discovered automatically from Chrome if omitted).
    pub app_url: Option<String>,
    /// Maximum number of tabs generating concurrently.
    pub max_concurrency: usize,
    /// Maximum idle session tabs kept warm in the LRU pool.
    pub max_idle_tabs: usize,
    /// Minimum stagger interval between two tab send actions (ms).
    pub min_interval_ms: u64,
    /// Maximum time a request waits for a concurrency slot + turn completion (secs).
    pub request_timeout_secs: u64,
    /// Default to Gemini Web Task mode (`任务`) for new chats.
    pub default_task_mode: bool,
    /// Prompts exceeding this UTF-16/char threshold are uploaded as a `.txt` attachment (0 disables).
    pub txt_upload_threshold: usize,
}

impl Default for WebPoolConfig {
    fn default() -> Self {
        Self {
            cdp_port: 9222,
            chrome_path: None,
            profile_dir: None,
            app_url: None,
            max_concurrency: 2,
            max_idle_tabs: 6,
            min_interval_ms: 1500,
            request_timeout_secs: 180,
            default_task_mode: true,
            txt_upload_threshold: 24_000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnRequest {
    /// Logical client session key for 1:1 chat pinning & strict per-session serialization.
    /// If `None`, runs in an isolated ephemeral tab and closes it on completion.
    pub session_key: Option<String>,
    /// Requested model ID (e.g. `gemini-web-auto`, `gemini-4-neon`, `gemini-4-carbon`).
    pub model: String,
    /// Optional thinking effort (`low`, `medium`, `high`).
    pub thinking_level: Option<String>,
    /// Full prompt (used on first turn of a session or if session must be recreated).
    pub full_prompt: String,
    /// Incremental prompt (used on subsequent turns of an already-pinned session).
    pub delta_prompt: Option<String>,
    /// Override Task mode (`任务`) for new chats; defaults to pool config.
    pub task_mode: Option<bool>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct TurnResponse {
    pub content: String,
    pub chat_url: String,
    pub model_used: String,
    pub used_incremental: bool,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PoolStats {
    pub cdp_port: u16,
    pub max_concurrency: usize,
    pub active_slots: usize,
    pub queued: usize,
    pub idle_tabs: usize,
    pub pinned_sessions: usize,
    pub total_requests: u64,
    pub total_errors: u64,
    pub cooldown_remaining_ms: u64,
    pub default_task_mode: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionSnapshot {
    pub session_key: String,
    pub chat_url: Option<String>,
    pub has_warm_tab: bool,
    pub turn_count: usize,
    pub idle_secs: u64,
    pub busy: bool,
}

struct SessionBinding {
    chat_url: Option<String>,
    tab: Option<CdpTab>,
    last_used: Instant,
    turn_count: usize,
}

impl SessionBinding {
    fn new() -> Self {
        Self {
            chat_url: None,
            tab: None,
            last_used: Instant::now(),
            turn_count: 0,
        }
    }
}

/// 4-layer concurrency controller & multiplexed CDP tab pool for Gemini Web:
/// 1. Global concurrency semaphore (`max_concurrency`)
/// 2. Per-session strict serialization lock (`sessions`)
/// 3. Multi-tab LRU pool (`max_idle_tabs`) with automatic Task mode
/// 4. Send pacing (`min_interval_ms`) + adaptive error cooldown
pub struct WebPool {
    pub config: WebPoolConfig,
    browser: CdpBrowser,
    app_url: String,
    semaphore: Arc<Semaphore>,
    sessions: Mutex<HashMap<String, Arc<Mutex<SessionBinding>>>>,
    last_send_at: Mutex<Option<Instant>>,
    cooldown_until: Mutex<Option<Instant>>,
    consecutive_errors: AtomicUsize,
    active_slots: AtomicUsize,
    queued_requests: AtomicUsize,
    total_requests: AtomicU64,
    total_errors: AtomicU64,
}

impl WebPool {
    pub async fn start(config: WebPoolConfig) -> Result<Arc<Self>, BridgeError> {
        let fallback_url = build_default_app_url();
        let launch_url = config.app_url.as_deref().unwrap_or(&fallback_url);
        let browser = CdpBrowser::connect_or_launch(
            config.cdp_port,
            config.chrome_path.as_deref(),
            config.profile_dir.as_deref(),
            Some(launch_url),
        )
        .await?;

        let app_url = resolve_app_url(&browser, config.app_url.as_deref(), &fallback_url).await;
        info!(
            "WebPool ready (cdp_port={}, max_concurrency={}, max_idle_tabs={}, default_task_mode={})",
            config.cdp_port, config.max_concurrency, config.max_idle_tabs, config.default_task_mode
        );

        let max_conc = config.max_concurrency.max(1);
        Ok(Arc::new(Self {
            config,
            browser,
            app_url,
            semaphore: Arc::new(Semaphore::new(max_conc)),
            sessions: Mutex::new(HashMap::new()),
            last_send_at: Mutex::new(None),
            cooldown_until: Mutex::new(None),
            consecutive_errors: AtomicUsize::new(0),
            active_slots: AtomicUsize::new(0),
            queued_requests: AtomicUsize::new(0),
            total_requests: AtomicU64::new(0),
            total_errors: AtomicU64::new(0),
        }))
    }

    pub async fn stats(&self) -> PoolStats {
        let (pinned_sessions, idle_tabs) = {
            let map = self.sessions.lock().await;
            let pinned = map.len();
            let mut warm = 0usize;
            for entry in map.values() {
                if let Ok(guard) = entry.try_lock() {
                    if guard.tab.is_some() {
                        warm += 1;
                    }
                }
            }
            (pinned, warm)
        };

        let cooldown_remaining_ms = {
            let guard = self.cooldown_until.lock().await;
            guard
                .map(|until| until.saturating_duration_since(Instant::now()).as_millis() as u64)
                .unwrap_or(0)
        };

        PoolStats {
            cdp_port: self.config.cdp_port,
            max_concurrency: self.config.max_concurrency.max(1),
            active_slots: self.active_slots.load(Ordering::Relaxed),
            queued: self.queued_requests.load(Ordering::Relaxed),
            idle_tabs,
            pinned_sessions,
            total_requests: self.total_requests.load(Ordering::Relaxed),
            total_errors: self.total_errors.load(Ordering::Relaxed),
            cooldown_remaining_ms,
            default_task_mode: self.config.default_task_mode,
        }
    }

    /// Execute one prompt turn with full 4-layer concurrency control.
    pub async fn execute_turn(&self, req: TurnRequest) -> Result<TurnResponse, BridgeError> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(self.config.request_timeout_secs.max(10));
        self.total_requests.fetch_add(1, Ordering::Relaxed);

        // Layer 2: Acquire per-session lock first (if pinned) so same-session requests serialize
        // without holding a global concurrency slot while waiting on their own session.
        let session_mutex = if let Some(key) = &req.session_key {
            let mut map = self.sessions.lock().await;
            Some(
                map.entry(key.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(SessionBinding::new())))
                    .clone(),
            )
        } else {
            None
        };

        let mut session_guard = match &session_mutex {
            Some(m) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                Some(
                    tokio::time::timeout(remaining, m.lock())
                        .await
                        .map_err(|_| {
                            BridgeError::Timeout(
                                "Timed out waiting for per-session serialization lock".into(),
                            )
                        })?,
                )
            }
            None => None,
        };

        // Layer 1: Acquire global concurrency slot from Semaphore.
        self.queued_requests.fetch_add(1, Ordering::Relaxed);
        let permit_res = tokio::time::timeout(
            deadline.saturating_duration_since(Instant::now()),
            self.semaphore.clone().acquire_owned(),
        )
        .await;
        self.queued_requests.fetch_sub(1, Ordering::Relaxed);

        let _permit = match permit_res {
            Ok(Ok(p)) => p,
            Ok(Err(_)) => {
                return Err(BridgeError::DriverUnavailable(
                    "Concurrency semaphore closed".into(),
                ));
            }
            Err(_) => {
                return Err(BridgeError::Timeout(
                    "Timed out waiting in concurrency queue".into(),
                ));
            }
        };

        self.active_slots.fetch_add(1, Ordering::Relaxed);
        let result = self
            .run_in_slot(&req, session_guard.as_deref_mut(), deadline, started)
            .await;
        self.active_slots.fetch_sub(1, Ordering::Relaxed);

        match &result {
            Ok(_) => {
                self.consecutive_errors.store(0, Ordering::Relaxed);
            }
            Err(err) => {
                self.total_errors.fetch_add(1, Ordering::Relaxed);
                let streak = self.consecutive_errors.fetch_add(1, Ordering::Relaxed) + 1;
                if matches!(err, BridgeError::CaptureFailed(_)) {
                    let backoff_secs = (streak as u64 * 3).min(20);
                    warn!(
                        "Gemini Web error streak={streak}; activating {backoff_secs}s adaptive cooldown"
                    );
                    let mut cd = self.cooldown_until.lock().await;
                    *cd = Some(Instant::now() + Duration::from_secs(backoff_secs));
                }
            }
        }

        // Evict oldest idle tabs if warm tab count exceeds `max_idle_tabs`.
        drop(session_guard);
        self.evict_excess_idle_tabs().await;

        result
    }

    async fn run_in_slot(
        &self,
        req: &TurnRequest,
        mut binding: Option<&mut SessionBinding>,
        deadline: Instant,
        started: Instant,
    ) -> Result<TurnResponse, BridgeError> {
        // Layer 4a: Honor adaptive error cooldown before dispatching.
        self.wait_for_cooldown(deadline).await?;

        // Layer 3: Obtain or create an isolated tab for this session.
        let task_mode = req.task_mode.unwrap_or(self.config.default_task_mode);
        let (tab, is_new_chat, ephemeral) = if let Some(b) = binding.as_deref_mut() {
            if let Some(existing) = b.tab.clone() {
                if tab_is_alive(&existing).await {
                    (existing, false, false)
                } else {
                    b.tab = None;
                    let target_url = b.chat_url.as_deref().unwrap_or(&self.app_url);
                    let fresh = self.browser.create_tab(target_url).await?;
                    b.tab = Some(fresh.clone());
                    (fresh, b.chat_url.is_none(), false)
                }
            } else {
                let target_url = b.chat_url.as_deref().unwrap_or(&self.app_url);
                let fresh = self.browser.create_tab(target_url).await?;
                b.tab = Some(fresh.clone());
                (fresh, b.chat_url.is_none(), false)
            }
        } else {
            let fresh = self.browser.create_tab(&self.app_url).await?;
            (fresh, true, true)
        };

        let exec_res = async {
            wait_for_composer(&tab, deadline).await?;

            if is_new_chat && task_mode {
                let switched = ensure_task_mode(&tab).await.unwrap_or(false);
                debug!("Tab {} task_mode switch={switched}", tab.target_id);
            }

            if req.model != "gemini-web-auto" {
                let _ = select_model_and_thinking(
                    &tab,
                    &req.model,
                    req.thinking_level.as_deref(),
                )
                .await;
            }

            let (prompt_to_send, used_incremental) = if !is_new_chat {
                if let Some(delta) = req.delta_prompt.as_deref().filter(|s| !s.trim().is_empty()) {
                    (delta, true)
                } else {
                    (req.full_prompt.as_str(), false)
                }
            } else {
                (req.full_prompt.as_str(), false)
            };

            let prev_reply_count = count_model_responses(&tab).await.unwrap_or(0);

            // Layer 4b: Pacing stagger so concurrent tabs don't hit Send on the exact same millisecond.
            self.wait_for_pacing(deadline).await?;

            submit_prompt(&tab, prompt_to_send, self.config.txt_upload_threshold).await?;
            let content = wait_for_reply(&tab, prev_reply_count, deadline).await?;
            let chat_url = get_current_url(&tab)
                .await
                .unwrap_or_else(|_| self.app_url.clone());

            Ok(TurnResponse {
                content,
                chat_url,
                model_used: req.model.clone(),
                used_incremental,
                duration_ms: started.elapsed().as_millis() as u64,
            })
        }
        .await;

        if ephemeral {
            tab.close().await;
        } else if let Some(b) = binding {
            b.last_used = Instant::now();
            match &exec_res {
                Ok(resp) => {
                    if resp.chat_url.contains("/app/") {
                        b.chat_url = Some(resp.chat_url.clone());
                    }
                    b.turn_count += 1;
                }
                Err(_) => {
                    // Close unhealthy tab so next turn recreates cleanly.
                    if let Some(bad_tab) = b.tab.take() {
                        bad_tab.close().await;
                    }
                }
            }
        }

        exec_res
    }

    async fn wait_for_cooldown(&self, deadline: Instant) -> Result<(), BridgeError> {
        let wait_dur = {
            let guard = self.cooldown_until.lock().await;
            guard.map(|until| until.saturating_duration_since(Instant::now()))
        };
        if let Some(dur) = wait_dur.filter(|d| !d.is_zero()) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if dur >= remaining {
                return Err(BridgeError::Timeout(
                    "Timed out while waiting for adaptive error cooldown".into(),
                ));
            }
            tokio::time::sleep(dur).await;
        }
        Ok(())
    }

    async fn wait_for_pacing(&self, deadline: Instant) -> Result<(), BridgeError> {
        if self.config.min_interval_ms == 0 {
            return Ok(());
        }
        let min_gap = Duration::from_millis(self.config.min_interval_ms);
        let mut guard = self.last_send_at.lock().await;
        if let Some(prev) = *guard {
            let elapsed = prev.elapsed();
            if elapsed < min_gap {
                let wait = min_gap - elapsed;
                if Instant::now() + wait >= deadline {
                    return Err(BridgeError::Timeout(
                        "Timed out while waiting for send pacing interval".into(),
                    ));
                }
                tokio::time::sleep(wait).await;
            }
        }
        *guard = Some(Instant::now());
        Ok(())
    }

    async fn evict_excess_idle_tabs(&self) {
        let max_idle = self.config.max_idle_tabs;
        let entries: Vec<(String, Arc<Mutex<SessionBinding>>)> = {
            let map = self.sessions.lock().await;
            map.iter().map(|(k, v)| (k.clone(), Arc::clone(v))).collect()
        };

        let mut warm_candidates: Vec<(Instant, Arc<Mutex<SessionBinding>>)> = Vec::new();
        for (_, arc) in entries {
            if let Ok(guard) = arc.try_lock() {
                if guard.tab.is_some() {
                    warm_candidates.push((guard.last_used, Arc::clone(&arc)));
                }
            }
        }

        if warm_candidates.len() <= max_idle {
            return;
        }

        warm_candidates.sort_by_key(|(ts, _)| *ts);
        let to_evict = warm_candidates.len() - max_idle;
        for (_, arc) in warm_candidates.into_iter().take(to_evict) {
            if let Ok(mut guard) = arc.try_lock() {
                if let Some(tab) = guard.tab.take() {
                    debug!("LRU evicting idle tab {}", tab.target_id);
                    tab.close().await;
                }
            }
        }
    }

    /// Snapshot all pinned sessions for the Harness console.
    pub async fn list_sessions(&self) -> Vec<SessionSnapshot> {
        let entries: Vec<(String, Arc<Mutex<SessionBinding>>)> = {
            let map = self.sessions.lock().await;
            map.iter().map(|(k, v)| (k.clone(), Arc::clone(v))).collect()
        };

        let mut snapshots = Vec::with_capacity(entries.len());
        for (key, arc) in entries {
            match arc.try_lock() {
                Ok(guard) => {
                    snapshots.push(SessionSnapshot {
                        session_key: key,
                        chat_url: guard.chat_url.clone(),
                        has_warm_tab: guard.tab.is_some(),
                        turn_count: guard.turn_count,
                        idle_secs: guard.last_used.elapsed().as_secs(),
                        busy: false,
                    });
                }
                Err(_) => {
                    snapshots.push(SessionSnapshot {
                        session_key: key,
                        chat_url: None,
                        has_warm_tab: true,
                        turn_count: 0,
                        idle_secs: 0,
                        busy: true,
                    });
                }
            }
        }
        snapshots.sort_by(|a, b| b.busy.cmp(&a.busy).then_with(|| a.idle_secs.cmp(&b.idle_secs)));
        snapshots
    }

    /// Close a warm tab (if any) and remove a pinned session by key.
    pub async fn close_session(&self, key: &str) -> bool {
        let removed = {
            let mut map = self.sessions.lock().await;
            map.remove(key)
        };
        if let Some(arc) = removed {
            if let Ok(mut guard) = arc.try_lock() {
                if let Some(tab) = guard.tab.take() {
                    tab.close().await;
                }
            }
            true
        } else {
            false
        }
    }

    /// Close all currently idle warm tabs while keeping pinned chat URLs intact.
    pub async fn clear_idle_tabs(&self) -> usize {
        let entries: Vec<Arc<Mutex<SessionBinding>>> = {
            let map = self.sessions.lock().await;
            map.values().cloned().collect()
        };
        let mut closed = 0usize;
        for arc in entries {
            if let Ok(mut guard) = arc.try_lock() {
                if let Some(tab) = guard.tab.take() {
                    tab.close().await;
                    closed += 1;
                }
            }
        }
        closed
    }
}

fn build_default_app_url() -> String {
    let scheme = "https";
    let host = "gemini.google.com";
    format!("{scheme}://{host}/app")
}

async fn resolve_app_url(browser: &CdpBrowser, configured: Option<&str>, fallback: &str) -> String {
    if let Some(url) = configured {
        return url.to_string();
    }
    if let Ok(targets) = browser.list_targets().await {
        for t in targets {
            if t.target_type == "page" && t.url.contains("gemini.google.com") {
                // Preserve account prefix like /u/1/app if present, stripping any specific chat id.
                if let Some(idx) = t.url.find("/app") {
                    return format!("{}/app", &t.url[..idx]);
                }
            }
        }
    }
    fallback.to_string()
}

async fn tab_is_alive(tab: &CdpTab) -> bool {
    tab.eval_json("document.readyState")
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| !s.is_empty()))
        .unwrap_or(false)
}

async fn get_current_url(tab: &CdpTab) -> Result<String, BridgeError> {
    let val = tab.eval_json("window.location.href").await?;
    Ok(val.as_str().unwrap_or_default().to_string())
}

async fn wait_for_composer(tab: &CdpTab, deadline: Instant) -> Result<(), BridgeError> {
    let script = r#"(() => {
        const sel = [
            'div.ql-editor[contenteditable="true"]',
            'rich-textarea [contenteditable="true"]',
            '[role="textbox"][contenteditable="true"]',
            'textarea'
        ];
        for (const s of sel) {
            const el = document.querySelector(s);
            if (el && el.offsetParent !== null) return true;
        }
        return false;
    })()"#;

    loop {
        if Instant::now() >= deadline {
            return Err(BridgeError::Timeout(
                "Timed out waiting for Gemini Web composer (check Chrome login)".into(),
            ));
        }
        match tab.eval_json(script).await {
            Ok(Value::Bool(true)) => return Ok(()),
            Err(BridgeError::DriverUnavailable(msg)) => {
                return Err(BridgeError::DriverUnavailable(msg));
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Attempt to switch a new Gemini Web chat into Task mode (`任务` / `Task`).
async fn ensure_task_mode(tab: &CdpTab) -> Result<bool, BridgeError> {
    let script = r#"(() => {
        const targets = ['任务', 'Task', 'Tasks'];
        const buttons = Array.from(document.querySelectorAll('button, [role="tab"], [role="radio"], [role="menuitem"]'));
        for (const el of buttons) {
            const txt = (el.innerText || el.getAttribute('aria-label') || '').trim();
            if (targets.some(t => txt === t || txt.startsWith(t + ' '))) {
                const pressed = el.getAttribute('aria-pressed') === 'true' || el.getAttribute('aria-selected') === 'true';
                if (!pressed) el.click();
                return true;
            }
        }
        return false;
    })()"#;

    let res = tab.eval_json(script).await?;
    if res.as_bool().unwrap_or(false) {
        tokio::time::sleep(Duration::from_millis(400)).await;
        return Ok(true);
    }
    Ok(false)
}

/// Best-effort model tier & thinking-level sync in Gemini Web's mode picker.
async fn select_model_and_thinking(
    tab: &CdpTab,
    model: &str,
    thinking_level: Option<&str>,
) -> Result<(), BridgeError> {
    let keywords: Vec<&str> = match model {
        "gemini-4-helium" => vec!["Helium", "氦", "Fast"],
        "gemini-4-neon" => vec!["Neon", "Thinking", "Pro"],
        "gemini-4-hydrogen" => vec!["Hydrogen", "氢"],
        "gemini-4-carbon" => vec!["Carbon", "Ultra"],
        _ => return Ok(()),
    };

    let kw_json = serde_json::to_string(&keywords).unwrap_or_else(|_| "[]".into());
    let thinking_json = serde_json::to_string(&thinking_level).unwrap_or_else(|_| "null".into());

    let script = format!(
        r#"(async () => {{
            const kws = {kw_json};
            const thinking = {thinking_json};
            const sleep = ms => new Promise(r => setTimeout(r, ms));
            const picker = document.querySelector('[data-test-id="bard-mode-menu-button"], button[aria-haspopup="menu"]');
            if (!picker) return false;
            picker.click();
            await sleep(250);
            const items = Array.from(document.querySelectorAll('[role="menuitem"], [role="option"], button'));
            for (const item of items) {{
                const txt = (item.innerText || item.getAttribute('aria-label') || '').trim();
                if (kws.some(k => txt.toLowerCase().includes(k.toLowerCase()))) {{
                    item.click();
                    await sleep(200);
                    break;
                }}
            }}
            if (thinking) {{
                const map = {{ low: ['低', 'Low'], medium: ['中', 'Medium'], high: ['高', 'High'] }};
                const tKws = map[thinking.toLowerCase()] || [];
                const tItems = Array.from(document.querySelectorAll('[role="menuitem"], [role="radio"], button'));
                for (const item of tItems) {{
                    const txt = (item.innerText || '').trim();
                    if (tKws.some(k => txt === k || txt.includes(k))) {{
                        item.click();
                        break;
                    }}
                }}
            }}
            return true;
        }})()"#
    );

    let _ = tab.eval_json(&script).await;
    Ok(())
}

async fn count_model_responses(tab: &CdpTab) -> Result<usize, BridgeError> {
    let script = r#"(() => {
        const nodes = document.querySelectorAll('model-response, [data-message-author-role="model"], .model-response-text');
        return nodes.length;
    })()"#;
    let val = tab.eval_json(script).await?;
    Ok(val.as_u64().unwrap_or(0) as usize)
}

async fn submit_prompt(
    tab: &CdpTab,
    prompt: &str,
    txt_upload_threshold: usize,
) -> Result<(), BridgeError> {
    let mut temp_file: Option<PathBuf> = None;
    let mut text_to_type = prompt.to_string();

    // Large-prompt fallback: upload as a `.txt` file attachment via CDP `DOM.setFileInputFiles`.
    if txt_upload_threshold > 0 && prompt.len() > txt_upload_threshold {
        let tmp = std::env::temp_dir().join(format!("gemini_prompt_{}.txt", Uuid::new_v4().simple()));
        if std::fs::write(&tmp, prompt).is_ok() {
            if tab.set_file_input("input[type=\"file\"]", &tmp).await.is_ok() {
                debug!("Uploaded large prompt ({} bytes) as TXT attachment", prompt.len());
                tokio::time::sleep(Duration::from_millis(800)).await;
                text_to_type = "Please read the attached prompt file completely and follow all instructions inside it.".to_string();
                temp_file = Some(tmp);
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    // Focus the composer editor without stealing desktop OS window focus.
    let focus_script = r#"(() => {
        const sel = [
            'div.ql-editor[contenteditable="true"]',
            'rich-textarea [contenteditable="true"]',
            '[role="textbox"][contenteditable="true"]',
            'textarea'
        ];
        for (const s of sel) {
            const el = document.querySelector(s);
            if (el && el.offsetParent !== null) {
                el.focus();
                if (el.tagName === 'TEXTAREA') {
                    el.value = '';
                } else {
                    el.innerText = '';
                }
                return true;
            }
        }
        return false;
    })()"#;

    let focused = tab.eval_json(focus_script).await?.as_bool().unwrap_or(false);
    if !focused {
        if let Some(p) = temp_file {
            let _ = std::fs::remove_file(p);
        }
        return Err(BridgeError::CaptureFailed(
            "Could not focus Gemini Web composer input".into(),
        ));
    }

    tab.insert_text(&text_to_type).await?;
    tokio::time::sleep(Duration::from_millis(180)).await;

    let click_send_script = r#"(() => {
        const selectors = [
            'button.send-button:not([disabled])',
            'button[aria-label*="Send"]:not([disabled])',
            'button[aria-label*="发送"]:not([disabled])',
            'button[aria-label*="提交"]:not([disabled])',
            'button[mattooltip*="Send"]:not([disabled])'
        ];
        for (const s of selectors) {
            const btn = document.querySelector(s);
            if (btn) {
                btn.click();
                return true;
            }
        }
        const ed = document.activeElement;
        if (ed) {
            ed.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', code: 'Enter', bubbles: true }));
            return true;
        }
        return false;
    })()"#;

    let sent = tab.eval_json(click_send_script).await?.as_bool().unwrap_or(false);
    if let Some(p) = temp_file {
        let _ = std::fs::remove_file(p);
    }
    if !sent {
        return Err(BridgeError::CaptureFailed(
            "Could not trigger Send button on Gemini Web".into(),
        ));
    }
    Ok(())
}

async fn wait_for_reply(
    tab: &CdpTab,
    prev_reply_count: usize,
    deadline: Instant,
) -> Result<String, BridgeError> {
    let poll_script = format!(
        r#"(() => {{
            const stopBtn = document.querySelector(
                'button[aria-label*="Stop"], button[aria-label*="停止"], button.stop-button, mat-icon[fonticon="stop"]'
            );
            const generating = Boolean(stopBtn && stopBtn.offsetParent !== null);

            const responses = Array.from(document.querySelectorAll('model-response, [data-message-author-role="model"]'));
            const count = responses.length;
            let text = '';
            if (count > 0) {{
                const last = responses[count - 1];
                const body = last.querySelector('.markdown, message-content, .model-response-text') || last;
                // Reconstruct text preserving fenced code blocks verbatim so HTML/JSON tags are never lost.
                const clone = body.cloneNode(true);
                clone.querySelectorAll('pre').forEach(pre => {{
                    const codeEl = pre.querySelector('code');
                    const raw = (codeEl ? codeEl.textContent : pre.textContent) || '';
                    let lang = '';
                    if (codeEl && codeEl.className) {{
                        const m = codeEl.className.match(/language-([a-zA-Z0-9_+-]+)/);
                        if (m) lang = m[1];
                    }}
                    const marker = document.createTextNode('\n```' + lang + '\n' + raw.trimEnd() + '\n```\n');
                    pre.replaceWith(marker);
                }});
                text = (clone.innerText || clone.textContent || '').trim();
            }}

            return {{
                generating,
                count,
                hasNew: count > {prev_reply_count},
                text
            }};
        }})()"#
    );

    let mut saw_activity = false;
    let mut last_text = String::new();
    let mut stable_ticks = 0usize;

    loop {
        if Instant::now() >= deadline {
            return Err(BridgeError::Timeout(
                "Timed out waiting for Gemini Web response".into(),
            ));
        }

        tokio::time::sleep(Duration::from_millis(350)).await;
        let state = tab.eval_json(&poll_script).await?;
        let generating = state
            .get("generating")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let has_new = state
            .get("hasNew")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let text = state
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        if generating || has_new {
            saw_activity = true;
        }

        if text.contains("I encountered an error doing what you asked") {
            return Err(BridgeError::CaptureFailed(
                "Gemini Web returned generic error ('I encountered an error doing what you asked')".into(),
            ));
        }

        if saw_activity && !generating && !text.is_empty() {
            if text == last_text {
                stable_ticks += 1;
                if stable_ticks >= 3 {
                    return Ok(text);
                }
            } else {
                last_text = text;
                stable_ticks = 0;
            }
        } else if !text.is_empty() {
            last_text = text;
            stable_ticks = 0;
        }
    }
}
