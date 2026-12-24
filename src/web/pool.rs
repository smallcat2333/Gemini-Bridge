use crate::error::BridgeError;
use crate::protocol::now_unix_ts;
use crate::web::accounts::{
    detect_quota_exhaustion, AccountConfig, AccountManager, AccountQuotaReport, AccountSnapshot,
    AccountStatus, AccountTarget, ModelQuotaEntry,
};
use crate::web::cdp_client::{CdpBrowser, CdpTab};
use crate::web::magpie_usage::estimate_tokens;
use crate::web::permissions::{
    build_permission_prompt, PermissionAuditEntry, PermissionBroker, PermissionDecision,
    PermissionMode, FINGERPRINT_COOLDOWN_MS, MAX_AUTO_APPROVALS_PER_TURN,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex, Notify, Semaphore};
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
    /// Desired browser headless mode (`Some(true)` = headless, `Some(false)` = headed, `None` = attach any / default headed).
    pub headless: Option<bool>,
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
    /// Default permission confirmation card strategy (`Bypass` auto-clicks `允许`).
    pub default_permission_mode: PermissionMode,
    /// Default Gemini Web thinking level (`low`, `medium`, `high`) for new chats.
    pub default_thinking_level: Option<String>,
    /// Prompts exceeding this UTF-16/char threshold are uploaded as a `.txt` attachment (0 disables).
    pub txt_upload_threshold: usize,
    /// Optional custom path for persisted multi-account config JSON.
    pub accounts_path: Option<PathBuf>,
    /// Optional Chrome Google `authuser` indices to pre-register (e.g. `[0, 1, 2]`).
    pub initial_authusers: Vec<u32>,
    /// Automatically relay A -> B -> C when an account hits quota limit or needs login.
    pub auto_relay: bool,
    /// Default cooldown seconds when Gemini Web doesn't state an exact reset time.
    pub default_quota_cooldown_secs: u64,
}

impl Default for WebPoolConfig {
    fn default() -> Self {
        Self {
            cdp_port: 9222,
            chrome_path: None,
            profile_dir: None,
            app_url: None,
            headless: None,
            max_concurrency: 2,
            max_idle_tabs: 6,
            min_interval_ms: 400,
            request_timeout_secs: 180,
            default_task_mode: false,
            default_permission_mode: PermissionMode::Bypass,
            default_thinking_level: None,
            txt_upload_threshold: 24_000,
            accounts_path: None,
            initial_authusers: Vec::new(),
            auto_relay: true,
            default_quota_cooldown_secs: 1800,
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
    /// Override Permission mode (`bypass` / `deny` / `fail_fast` / `project`); defaults to live broker mode.
    pub permission_mode: Option<PermissionMode>,
    /// Optional explicit account ID override (e.g. `u0`, `u1`).
    pub account_id: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct TurnResponse {
    pub content: String,
    pub chat_url: String,
    pub model_used: String,
    pub used_incremental: bool,
    pub used_standby_tab: bool,
    pub task_mode_active: bool,
    pub permission_mode_used: String,
    pub permissions_handled: Vec<PermissionAuditEntry>,
    pub ttft_ms: Option<u64>,
    pub duration_ms: u64,
    pub account_id: String,
    pub account_display: String,
    pub tries: usize,
    pub relayed_from: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PoolStats {
    pub cdp_port: u16,
    pub cdp_host_kind: String,
    pub cdp_host_label: String,
    pub cdp_host_browser: String,
    pub cdp_host_pid: Option<u32>,
    pub headless: bool,
    pub max_concurrency: usize,
    pub active_slots: usize,
    pub queued: usize,
    pub idle_tabs: usize,
    pub standby_tabs: usize,
    pub pinned_sessions: usize,
    pub total_requests: u64,
    pub total_errors: u64,
    pub cooldown_remaining_ms: u64,
    pub default_task_mode: bool,
    pub task_mode_supported: bool,
    pub verified_task_turns: u64,
    pub fallback_chat_turns: u64,
    /// `"task_verified"` | `"task_pending"` | `"chat_fallback"` | `"chat"`
    pub effective_mode: String,
    pub permission_mode: String,
    pub auto_approved_total: u64,
    pub auto_skipped_total: u64,
    pub pending_permissions: usize,
    pub default_thinking_level: Option<String>,
    pub active_account_id: String,
    pub active_account_display: String,
    pub account_count: usize,
    pub ready_accounts: usize,
    pub auto_relay: bool,
    pub relay_count: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionSnapshot {
    pub session_key: String,
    pub account_id: Option<String>,
    pub chat_url: Option<String>,
    pub has_warm_tab: bool,
    pub task_mode_active: bool,
    pub turn_count: usize,
    pub idle_secs: u64,
    pub busy: bool,
}

struct SessionBinding {
    account_id: Option<String>,
    chat_url: Option<String>,
    tab: Option<CdpTab>,
    task_mode_active: bool,
    last_used: Instant,
    turn_count: usize,
}

impl SessionBinding {
    fn new() -> Self {
        Self {
            account_id: None,
            chat_url: None,
            tab: None,
            task_mode_active: false,
            last_used: Instant::now(),
            turn_count: 0,
        }
    }
}

/// 4-layer concurrency controller, multi-account relay scheduler & multiplexed CDP tab pool for Gemini Web:
/// 1. Global concurrency semaphore (`max_concurrency`)
/// 2. Per-session strict serialization lock (`sessions`)
/// 3. Multi-tab LRU pool (`max_idle_tabs`) + Pre-warmed Standby Blank Tab Pool (`standby_tabs`)
/// 4. Send pacing (`min_interval_ms`) + adaptive error cooldown + A -> B -> C quota relay
pub struct WebPool {
    pub config: WebPoolConfig,
    browser: CdpBrowser,
    #[allow(dead_code)]
    app_url: String,
    accounts: Arc<AccountManager>,
    permissions: Arc<PermissionBroker>,
    semaphore: Arc<Semaphore>,
    sessions: Mutex<HashMap<String, Arc<Mutex<SessionBinding>>>>,
    standby_target: usize,
    standby_tabs: Mutex<Vec<(String, CdpTab)>>,
    standby_filling: AtomicUsize,
    standby_notify: Notify,
    self_weak: OnceLock<Weak<Self>>,
    last_send_at: Mutex<Option<Instant>>,
    cooldown_until: Mutex<Option<Instant>>,
    consecutive_errors: AtomicUsize,
    active_slots: AtomicUsize,
    queued_requests: AtomicUsize,
    total_requests: AtomicU64,
    total_errors: AtomicU64,
    verified_task_turns: AtomicU64,
    fallback_chat_turns: AtomicU64,
}

impl WebPool {
    pub async fn start(config: WebPoolConfig) -> Result<Arc<Self>, BridgeError> {
        let accounts = Arc::new(AccountManager::load_or_init(
            config.accounts_path.clone(),
            &config.initial_authusers,
            config.app_url.as_deref(),
            config.auto_relay,
            config.default_quota_cooldown_secs,
        ));
        let active_target = accounts.active_target();
        let fallback_url = active_target.app_url.clone();
        let launch_url = config.app_url.as_deref().unwrap_or(&fallback_url);
        let browser = CdpBrowser::connect_or_launch(
            config.cdp_port,
            config.chrome_path.as_deref(),
            config.profile_dir.as_deref(),
            Some(launch_url),
            config.headless,
        )
        .await?;

        let app_url = resolve_app_url(&browser, config.app_url.as_deref(), &fallback_url).await;
        let max_conc = config.max_concurrency.max(1);
        let standby_target = if config.max_idle_tabs > 1 {
            max_conc.clamp(1, 2)
        } else {
            0
        };

        let adopted: Vec<(String, CdpTab)> = if standby_target > 0 {
            adopt_existing_blank_tabs(
                &browser,
                &active_target.app_url,
                standby_target,
                config.default_task_mode,
            )
            .await
            .into_iter()
            .map(|t| (active_target.id.clone(), t))
            .collect()
        } else {
            Vec::new()
        };

        info!(
            "WebPool ready (cdp_port={}, headless={}, active_account={}, accounts={}, auto_relay={}, max_concurrency={}, max_idle_tabs={}, standby_target={}, adopted_standby={})",
            config.cdp_port,
            browser.is_headless(),
            active_target.display_name,
            accounts.list_snapshots().len(),
            accounts.auto_relay_enabled(),
            config.max_concurrency,
            config.max_idle_tabs,
            standby_target,
            adopted.len(),
        );

        let permissions = Arc::new(PermissionBroker::new(config.default_permission_mode));
        let pool = Arc::new(Self {
            config,
            browser,
            app_url,
            accounts,
            permissions,
            semaphore: Arc::new(Semaphore::new(max_conc)),
            sessions: Mutex::new(HashMap::new()),
            standby_target,
            standby_tabs: Mutex::new(adopted),
            standby_filling: AtomicUsize::new(0),
            standby_notify: Notify::new(),
            self_weak: OnceLock::new(),
            last_send_at: Mutex::new(None),
            cooldown_until: Mutex::new(None),
            consecutive_errors: AtomicUsize::new(0),
            active_slots: AtomicUsize::new(0),
            queued_requests: AtomicUsize::new(0),
            total_requests: AtomicU64::new(0),
            total_errors: AtomicU64::new(0),
            verified_task_turns: AtomicU64::new(0),
            fallback_chat_turns: AtomicU64::new(0),
        });

        let _ = pool.self_weak.set(Arc::downgrade(&pool));
        pool.spawn_standby_replenish();

        Ok(pool)
    }

    pub fn accounts_manager(&self) -> &Arc<AccountManager> {
        &self.accounts
    }

    pub fn permission_broker(&self) -> &Arc<PermissionBroker> {
        &self.permissions
    }

    pub async fn drain_standby_tabs(&self) {
        let tabs: Vec<(String, CdpTab)> = {
            let mut guard = self.standby_tabs.lock().await;
            std::mem::take(&mut *guard)
        };
        for (_, tab) in tabs {
            tab.close().await;
        }
    }

    pub async fn switch_account(&self, account_id: &str) -> Result<AccountSnapshot, BridgeError> {
        let snap = self.accounts.switch_active(account_id)?;
        self.drain_standby_tabs().await;
        self.spawn_standby_replenish();
        Ok(snap)
    }

    fn spawn_standby_replenish(&self) {
        if self.standby_target == 0 {
            return;
        }
        let Some(weak) = self.self_weak.get() else {
            return;
        };
        let Some(pool) = weak.upgrade() else {
            return;
        };

        tokio::spawn(async move {
            loop {
                let active_id = pool.accounts.active_target().id;
                let current_ready = {
                    let guard = pool.standby_tabs.lock().await;
                    guard.iter().filter(|(id, _)| id == &active_id).count()
                };
                let inflight = pool.standby_filling.load(Ordering::Acquire);
                if current_ready + inflight >= pool.standby_target {
                    break;
                }
                pool.standby_filling.fetch_add(1, Ordering::AcqRel);
                let p = Arc::clone(&pool);
                tokio::spawn(async move {
                    let warm_res = p.create_warmed_blank_tab().await;
                    p.standby_filling.fetch_sub(1, Ordering::AcqRel);
                    match warm_res {
                        Ok((acc_id, tab)) => {
                            let current_active = p.accounts.active_target().id;
                            let mut guard = p.standby_tabs.lock().await;
                            if acc_id == current_active && guard.len() < p.standby_target {
                                debug!("Standby blank tab ready for account {}: {}", acc_id, tab.target_id);
                                guard.push((acc_id, tab));
                                drop(guard);
                                p.standby_notify.notify_waiters();
                            } else {
                                drop(guard);
                                tab.close().await;
                            }
                        }
                        Err(e) => {
                            debug!("Standby blank tab pre-warm failed: {e}");
                            p.standby_notify.notify_waiters();
                        }
                    }
                });
            }
        });
    }

    async fn create_warmed_blank_tab(&self) -> Result<(String, CdpTab), BridgeError> {
        let target = self.accounts.active_target();
        let tab = self.browser.create_tab(&target.app_url).await?;
        let warm_deadline = Instant::now() + Duration::from_secs(25);
        if let Err(e) = wait_for_composer(&tab, warm_deadline).await {
            tab.close().await;
            return Err(e);
        }
        if self.config.default_task_mode {
            let is_desktop = self.browser.host_info().kind.is_gemini_desktop();
            let _ = ensure_task_mode(&tab, is_desktop).await;
        }
        Ok((target.id, tab))
    }

    async fn pop_ready_standby(&self, account_id: &str) -> Option<CdpTab> {
        loop {
            let candidate = {
                let mut guard = self.standby_tabs.lock().await;
                if let Some(pos) = guard.iter().position(|(id, _)| id == account_id) {
                    Some(guard.remove(pos).1)
                } else {
                    None
                }
            }?;
            if composer_is_ready(&candidate).await {
                self.spawn_standby_replenish();
                return Some(candidate);
            }
            candidate.close().await;
        }
    }

    async fn acquire_blank_tab(
        &self,
        account: &AccountTarget,
        deadline: Instant,
    ) -> Result<(CdpTab, bool), BridgeError> {
        if let Some(tab) = self.pop_ready_standby(&account.id).await {
            return Ok((tab, true));
        }

        let is_active = self.accounts.active_target().id == account.id;
        if self.standby_target > 0 && is_active {
            self.spawn_standby_replenish();
            let wait_cap = Instant::now() + Duration::from_millis(3800);
            let wait_until = if wait_cap < deadline {
                wait_cap
            } else {
                deadline
            };

            while self.standby_filling.load(Ordering::Acquire) > 0 && Instant::now() < wait_until {
                let notified = self.standby_notify.notified();
                tokio::pin!(notified);
                if let Some(tab) = self.pop_ready_standby(&account.id).await {
                    return Ok((tab, true));
                }
                let rem = wait_until.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let _ = tokio::time::timeout(rem, notified).await;
                if let Some(tab) = self.pop_ready_standby(&account.id).await {
                    return Ok((tab, true));
                }
            }
        }

        let fresh = self.browser.create_tab(&account.app_url).await?;
        if is_active {
            self.spawn_standby_replenish();
        }
        Ok((fresh, false))
    }

    pub async fn open_browser_window(&self) -> Result<String, BridgeError> {
        let active = self.accounts.active_target();
        self.browser.focus_or_open_page(&active.app_url).await
    }

    pub async fn open_add_account_login(&self) -> Result<String, BridgeError> {
        let add_url = "https://accounts.google.com/AddSession?continue=https://gemini.google.com/app";
        self.browser.focus_or_open_page(add_url).await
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

        let standby_tabs = self.standby_tabs.lock().await.len();

        let cooldown_remaining_ms = {
            let guard = self.cooldown_until.lock().await;
            guard
                .map(|until| until.saturating_duration_since(Instant::now()).as_millis() as u64)
                .unwrap_or(0)
        };

        let host = self.browser.host_info();
        let verified = self.verified_task_turns.load(Ordering::Relaxed);
        let fallback = self.fallback_chat_turns.load(Ordering::Relaxed);
        let is_desktop = host.kind.is_gemini_desktop();
        let task_mode_supported = is_desktop || verified > 0;
        let effective_mode = if !self.config.default_task_mode {
            "chat".to_string()
        } else if verified > 0 {
            "task_verified".to_string()
        } else if fallback > 0 || !is_desktop {
            "chat_fallback".to_string()
        } else {
            "task_pending".to_string()
        };

        let active = self.accounts.active_target();
        let snapshots = self.accounts.list_snapshots();
        let ready_accounts = snapshots
            .iter()
            .filter(|s| s.enabled && s.status == AccountStatus::Ready)
            .count();

        let pending_permissions = self.permissions.pending_count().await;

        PoolStats {
            cdp_port: self.config.cdp_port,
            cdp_host_kind: host.kind.as_str().to_string(),
            cdp_host_label: host.label,
            cdp_host_browser: host.browser_version,
            cdp_host_pid: host.pid,
            headless: host.headless,
            max_concurrency: self.config.max_concurrency.max(1),
            active_slots: self.active_slots.load(Ordering::Relaxed),
            queued: self.queued_requests.load(Ordering::Relaxed),
            idle_tabs,
            standby_tabs,
            pinned_sessions,
            total_requests: self.total_requests.load(Ordering::Relaxed),
            total_errors: self.total_errors.load(Ordering::Relaxed),
            cooldown_remaining_ms,
            default_task_mode: self.config.default_task_mode,
            task_mode_supported,
            verified_task_turns: verified,
            fallback_chat_turns: fallback,
            effective_mode,
            permission_mode: self.permissions.current_mode().as_str().to_string(),
            auto_approved_total: self.permissions.auto_approved_total.load(Ordering::Relaxed),
            auto_skipped_total: self.permissions.auto_skipped_total.load(Ordering::Relaxed),
            pending_permissions,
            default_thinking_level: self.config.default_thinking_level.clone(),
            active_account_id: active.id,
            active_account_display: active.display_name,
            account_count: snapshots.len(),
            ready_accounts,
            auto_relay: self.accounts.auto_relay_enabled(),
            relay_count: self.accounts.relay_count(),
        }
    }

    /// Execute one prompt turn synchronously with full 4-layer concurrency control.
    pub async fn execute_turn(&self, req: TurnRequest) -> Result<TurnResponse, BridgeError> {
        self.execute_turn_with_stream(req, None).await
    }

    /// Execute one prompt turn, optionally streaming live DOM text deltas over `delta_tx`.
    pub async fn execute_turn_with_stream(
        &self,
        req: TurnRequest,
        delta_tx: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<TurnResponse, BridgeError> {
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
            .run_in_slot(
                &req,
                session_guard.as_deref_mut(),
                deadline,
                started,
                delta_tx,
            )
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
        delta_tx: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<TurnResponse, BridgeError> {
        // Layer 4a: Honor adaptive error cooldown before dispatching.
        self.wait_for_cooldown(deadline).await?;

        let mut tried_accounts: Vec<String> = Vec::new();
        let mut tries: usize = 0;
        let mut relayed_from: Option<String> = None;

        loop {
            let preferred = if tries == 0 {
                req.account_id.as_deref()
            } else {
                None
            };
            let Some(account) =
                self.accounts
                    .select_for_request(&req.model, preferred, &tried_accounts)
            else {
                let active = self.accounts.active_target();
                let summary = self.accounts.earliest_reset_summary();
                return Err(BridgeError::QuotaExhausted {
                    account_id: active.id,
                    model: req.model.clone(),
                    reason: format!("所有可用账号均已达到限额或需要登录 ({summary})"),
                    reset_hint: None,
                    cooldown_secs: self.config.default_quota_cooldown_secs,
                });
            };

            tries += 1;
            tried_accounts.push(account.id.clone());

            let mut emitted_any = false;
            let attempt_res = self
                .run_single_attempt(
                    req,
                    &account,
                    binding.as_deref_mut(),
                    deadline,
                    started,
                    delta_tx.as_ref(),
                    &mut emitted_any,
                )
                .await;

            match attempt_res {
                Ok(mut resp) => {
                    resp.tries = tries;
                    resp.relayed_from = relayed_from;
                    self.accounts.record_usage(
                        &account.id,
                        true,
                        resp.input_tokens,
                        resp.output_tokens,
                    );
                    return Ok(resp);
                }
                Err(BridgeError::QuotaExhausted {
                    account_id: _,
                    model,
                    reason,
                    reset_hint,
                    cooldown_secs,
                }) => {
                    self.accounts.record_usage(&account.id, false, 0, 0);
                    let next = self.accounts.mark_quota_exhausted(
                        &account.id,
                        &model,
                        &reason,
                        reset_hint.clone(),
                        cooldown_secs,
                    );
                    if !emitted_any && next.is_some() {
                        if relayed_from.is_none() {
                            relayed_from = Some(account.display_name.clone());
                        }
                        self.drain_standby_tabs().await;
                        self.spawn_standby_replenish();
                        warn!(
                            "Account '{}' hit quota limit before streaming started; automatically relaying to next account",
                            account.display_name
                        );
                        continue;
                    }
                    return Err(BridgeError::QuotaExhausted {
                        account_id: account.id,
                        model,
                        reason,
                        reset_hint,
                        cooldown_secs,
                    });
                }
                Err(BridgeError::LoginRequired(reason)) => {
                    self.accounts.record_usage(&account.id, false, 0, 0);
                    let next = self.accounts.mark_login_required(&account.id, &reason);
                    if !emitted_any && next.is_some() {
                        if relayed_from.is_none() {
                            relayed_from = Some(account.display_name.clone());
                        }
                        self.drain_standby_tabs().await;
                        self.spawn_standby_replenish();
                        warn!(
                            "Account '{}' requires login; automatically relaying to next account",
                            account.display_name
                        );
                        continue;
                    }
                    return Err(BridgeError::LoginRequired(reason));
                }
                Err(other) => {
                    self.accounts.record_usage(&account.id, false, 0, 0);
                    return Err(other);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_single_attempt(
        &self,
        req: &TurnRequest,
        account: &AccountTarget,
        mut binding: Option<&mut SessionBinding>,
        deadline: Instant,
        started: Instant,
        delta_tx: Option<&mpsc::UnboundedSender<String>>,
        emitted_any: &mut bool,
    ) -> Result<TurnResponse, BridgeError> {
        // Layer 3: Obtain a warm session tab, pop a pre-warmed blank standby tab, or create one.
        let task_mode = req.task_mode.unwrap_or(self.config.default_task_mode);
        let (tab, is_new_chat, ephemeral, used_standby_tab, composer_verified) =
            if let Some(b) = binding.as_deref_mut() {
                // If this session was previously pinned to a different account (e.g. A -> B relay),
                // detach the old tab & chat URL so Account B starts cleanly with `req.full_prompt`.
                if b.account_id.as_deref() != Some(account.id.as_str()) {
                    if let Some(old_tab) = b.tab.take() {
                        old_tab.close().await;
                    }
                    b.chat_url = None;
                    b.task_mode_active = false;
                    b.account_id = Some(account.id.clone());
                }

                if let Some(existing) = b.tab.clone() {
                    if composer_is_ready(&existing).await {
                        (existing, false, false, false, true)
                    } else if tab_is_alive(&existing).await {
                        (existing, false, false, false, false)
                    } else {
                        b.tab = None;
                        if let Some(saved_url) = b.chat_url.as_deref() {
                            let fresh = self.browser.create_tab(saved_url).await?;
                            b.tab = Some(fresh.clone());
                            (fresh, false, false, false, false)
                        } else {
                            let (fresh, from_standby) =
                                self.acquire_blank_tab(account, deadline).await?;
                            b.tab = Some(fresh.clone());
                            (fresh, true, false, from_standby, from_standby)
                        }
                    }
                } else if let Some(saved_url) = b.chat_url.as_deref() {
                    let fresh = self.browser.create_tab(saved_url).await?;
                    b.tab = Some(fresh.clone());
                    (fresh, false, false, false, false)
                } else {
                    let (fresh, from_standby) = self.acquire_blank_tab(account, deadline).await?;
                    b.tab = Some(fresh.clone());
                    (fresh, true, false, from_standby, from_standby)
                }
            } else {
                let (fresh, from_standby) = self.acquire_blank_tab(account, deadline).await?;
                (fresh, true, true, from_standby, from_standby)
            };

        let prev_task_mode_active = binding.as_deref().map(|b| b.task_mode_active).unwrap_or(false);
        let host = self.browser.host_info();

        let exec_res = async {
            if !composer_verified {
                wait_for_composer(&tab, deadline).await?;
            }

            let task_mode_active = if is_new_chat {
                if task_mode {
                    let verified = if used_standby_tab && check_task_mode_verified(&tab).await {
                        true
                    } else {
                        ensure_task_mode(&tab, host.kind.is_gemini_desktop())
                            .await
                            .unwrap_or(false)
                    };
                    if verified {
                        self.verified_task_turns.fetch_add(1, Ordering::Relaxed);
                        debug!("Tab {} verified in Task Mode", tab.target_id);
                    } else {
                        let fb_idx = self.fallback_chat_turns.fetch_add(1, Ordering::Relaxed);
                        if fb_idx == 0 {
                            info!(
                                "CDP host {} ({}) did not activate desktop Task Mode toggle; falling back to Web Chat mode",
                                host.label,
                                host.browser_version
                            );
                        } else {
                            debug!(
                                "Tab {} Task Mode unavailable on {}; continuing in Chat mode",
                                tab.target_id,
                                host.label
                            );
                        }
                    }
                    verified
                } else {
                    false
                }
            } else if prev_task_mode_active {
                true
            } else if task_mode {
                check_task_mode_verified(&tab).await
            } else {
                false
            };

            let effective_thinking = req
                .thinking_level
                .as_deref()
                .or(self.config.default_thinking_level.as_deref());
            if req.model != "gemini-web-auto" || effective_thinking.is_some() {
                let _ = select_model_and_thinking(&tab, &req.model, effective_thinking).await;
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

            let prev_reply_count = if is_new_chat && used_standby_tab {
                0
            } else {
                count_model_responses(&tab).await.unwrap_or(0)
            };

            // Layer 4b: Pacing stagger so concurrent tabs don't hit Send on the exact same millisecond.
            self.wait_for_pacing(deadline).await?;

            let effective_perm_mode = req
                .permission_mode
                .unwrap_or_else(|| self.permissions.current_mode());

            submit_prompt(&tab, prompt_to_send, self.config.txt_upload_threshold).await?;
            let (content, ttft_ms, permissions_handled) = wait_for_reply_stream(
                &tab,
                prev_reply_count,
                started,
                deadline,
                delta_tx,
                emitted_any,
                &account.id,
                &req.model,
                &self.permissions,
                effective_perm_mode,
                req.session_key.as_deref(),
            )
            .await?;
            let chat_url = get_current_url(&tab)
                .await
                .unwrap_or_else(|_| account.app_url.clone());

            let input_tokens = estimate_tokens(prompt_to_send);
            let output_tokens = estimate_tokens(&content);

            Ok(TurnResponse {
                content,
                chat_url,
                model_used: req.model.clone(),
                used_incremental,
                used_standby_tab,
                task_mode_active,
                permission_mode_used: effective_perm_mode.as_str().to_string(),
                permissions_handled,
                ttft_ms,
                duration_ms: started.elapsed().as_millis() as u64,
                account_id: account.id.clone(),
                account_display: account.display_name.clone(),
                tries: 1,
                relayed_from: None,
                input_tokens,
                output_tokens,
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
                    b.account_id = Some(account.id.clone());
                    b.task_mode_active = resp.task_mode_active;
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

    /// Actively probe a specific account's signed-in identity, subscription tier, active limit banners,
    /// and model picker availability directly from Gemini Web DOM.
    pub async fn probe_account_quota(
        &self,
        account_id: &str,
    ) -> Result<AccountQuotaReport, BridgeError> {
        let target = self
            .accounts
            .get_target(account_id)
            .ok_or_else(|| BridgeError::Other(anyhow::anyhow!("Account not found: {account_id}")))?;

        let tab = self.browser.create_tab(&target.app_url).await?;
        let deadline = Instant::now() + Duration::from_secs(20);
        let composer_res = wait_for_composer(&tab, deadline).await;

        let report = match composer_res {
            Err(BridgeError::LoginRequired(reason)) => AccountQuotaReport {
                account_id: target.id.clone(),
                authuser: target.authuser,
                email: None,
                plan_tier: None,
                logged_in: false,
                models: Vec::new(),
                banners: vec![reason],
                reset_hint: None,
                checked_at: now_unix_ts(),
            },
            Err(e) => {
                tab.close().await;
                return Err(e);
            }
            Ok(()) => {
                let raw = probe_tab_quota_dom(&tab).await.unwrap_or(Value::Null);
                let email = raw
                    .get("email")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let plan_tier = raw
                    .get("planTier")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let banners: Vec<String> = raw
                    .get("banners")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(str::trim).filter(|s| !s.is_empty()))
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let models: Vec<ModelQuotaEntry> = raw
                    .get("models")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| {
                                let label = item.get("label")?.as_str()?.trim().to_string();
                                if label.is_empty() {
                                    return None;
                                }
                                let model_id = item
                                    .get("modelId")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("unknown")
                                    .to_string();
                                let status = item
                                    .get("status")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("available")
                                    .to_string();
                                let note = item
                                    .get("note")
                                    .and_then(|v| v.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(String::from);
                                Some(ModelQuotaEntry {
                                    model_id,
                                    label,
                                    status,
                                    note,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let mut reset_hint: Option<String> = None;
                for b in &banners {
                    if let Some((_, hint, secs)) = detect_quota_exhaustion(b) {
                        if reset_hint.is_none() {
                            reset_hint = hint.clone();
                        }
                        self.accounts.mark_quota_exhausted(
                            &target.id,
                            "gemini-web-auto",
                            b,
                            hint,
                            secs,
                        );
                    }
                }
                for m in &models {
                    if m.status == "limited" || m.status == "disabled" {
                        if let Some(ref note) = m.note {
                            if let Some((_, hint, secs)) = detect_quota_exhaustion(note) {
                                if reset_hint.is_none() {
                                    reset_hint = hint.clone();
                                }
                                if m.model_id != "unknown" {
                                    self.accounts.mark_quota_exhausted(
                                        &target.id,
                                        &m.model_id,
                                        note,
                                        hint,
                                        secs,
                                    );
                                }
                            }
                        }
                    }
                }

                AccountQuotaReport {
                    account_id: target.id.clone(),
                    authuser: target.authuser,
                    email,
                    plan_tier,
                    logged_in: true,
                    models,
                    banners,
                    reset_hint,
                    checked_at: now_unix_ts(),
                }
            }
        };

        tab.close().await;
        self.accounts.update_quota_report(&target.id, report.clone());
        Ok(report)
    }

    pub async fn probe_all_accounts_quota(&self) -> Vec<AccountQuotaReport> {
        let ids: Vec<String> = self
            .accounts
            .list_snapshots()
            .into_iter()
            .map(|a| a.id)
            .collect();
        let mut reports = Vec::with_capacity(ids.len());
        for id in ids {
            match self.probe_account_quota(&id).await {
                Ok(rep) => reports.push(rep),
                Err(e) => {
                    warn!("Quota probe failed for account '{id}': {e}");
                    let authuser = self
                        .accounts
                        .get_target(&id)
                        .map(|t| t.authuser)
                        .unwrap_or(0);
                    reports.push(AccountQuotaReport {
                        account_id: id,
                        authuser,
                        email: None,
                        plan_tier: None,
                        logged_in: false,
                        models: Vec::new(),
                        banners: vec![e.to_string()],
                        reset_hint: None,
                        checked_at: now_unix_ts(),
                    });
                }
            }
        }
        reports
    }

    /// Scan Chrome profile slots `/u/0/app` .. `/u/{max_slots-1}/app` to automatically discover
    /// distinct signed-in Google accounts and register them into `AccountManager`.
    pub async fn discover_signed_in_accounts(&self, max_slots: u32) -> Vec<AccountSnapshot> {
        let mut seen_emails: std::collections::HashSet<String> = std::collections::HashSet::new();
        let slots = max_slots.clamp(1, 6);

        for slot in 0..slots {
            let url = format!("https://gemini.google.com/u/{slot}/app");
            let Ok(tab) = self.browser.create_tab(&url).await else {
                continue;
            };
            let deadline = Instant::now() + Duration::from_secs(12);
            if wait_for_composer(&tab, deadline).await.is_ok() {
                let raw = probe_tab_identity_dom(&tab).await.unwrap_or(Value::Null);
                let email = raw
                    .get("email")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let plan_tier = raw
                    .get("planTier")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);

                let final_url = get_current_url(&tab).await.unwrap_or_default();
                let effective_slot = crate::web::accounts::extract_authuser_from_url(&final_url)
                    .unwrap_or(slot);

                let is_duplicate_email = email
                    .as_deref()
                    .is_some_and(|e| !seen_emails.insert(e.to_ascii_lowercase()));

                if !is_duplicate_email && (slot == 0 || effective_slot == slot || email.is_some()) {
                    let id = format!("u{slot}");
                    let letter = (b'A' + (slot.min(25) as u8)) as char;
                    let label = email
                        .clone()
                        .unwrap_or_else(|| format!("账号 {letter} (u/{slot})"));
                    if self.accounts.get_target(&id).is_some() {
                        self.accounts.update_identity(&id, email, plan_tier);
                    } else {
                        self.accounts.upsert_account(AccountConfig {
                            id,
                            label,
                            authuser: slot,
                            app_url: None,
                            email,
                            plan_tier,
                            enabled: true,
                            priority: slot,
                        });
                    }
                }
            }
            tab.close().await;
        }

        self.accounts.list_snapshots()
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
                        account_id: guard.account_id.clone(),
                        chat_url: guard.chat_url.clone(),
                        has_warm_tab: guard.tab.is_some(),
                        task_mode_active: guard.task_mode_active,
                        turn_count: guard.turn_count,
                        idle_secs: guard.last_used.elapsed().as_secs(),
                        busy: false,
                    });
                }
                Err(_) => {
                    snapshots.push(SessionSnapshot {
                        session_key: key,
                        account_id: None,
                        chat_url: None,
                        has_warm_tab: true,
                        task_mode_active: false,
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

    /// Close all currently idle warm session tabs while keeping pinned chat URLs & standby pool intact.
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

/// Adopt extra already-open blank `/app` tabs (leaving the first `/app` tab untouched for the user)
/// so gateway restarts reclaim previously pre-warmed tabs instantaneously without tab accumulation.
async fn adopt_existing_blank_tabs(
    browser: &CdpBrowser,
    app_url: &str,
    limit: usize,
    default_task_mode: bool,
) -> Vec<CdpTab> {
    let Ok(targets) = browser.list_targets().await else {
        return Vec::new();
    };
    let normalized_app = app_url.trim_end_matches('/');
    let blank_candidates: Vec<String> = targets
        .into_iter()
        .filter(|t| {
            t.target_type == "page"
                && !t.id.is_empty()
                && t.url.trim_end_matches('/') == normalized_app
        })
        .map(|t| t.id)
        .collect();

    // Always leave at least 1 blank `/app` tab untouched in case the user is typing in it.
    if blank_candidates.len() <= 1 {
        return Vec::new();
    }

    let check_script = r#"(() => {
        const sel = 'div.ql-editor[contenteditable="true"], rich-textarea [contenteditable="true"], [role="textbox"][contenteditable="true"], textarea';
        const el = document.querySelector(sel);
        if (!el || el.offsetParent === null) return false;
        const txt = (el.tagName === 'TEXTAREA' ? el.value : (el.innerText || el.textContent || '')).trim();
        if (txt.length > 0) return false;
        const replies = document.querySelectorAll('model-response, [data-message-author-role="model"]');
        return replies.length === 0;
    })()"#;

    let mut adopted = Vec::new();
    for target_id in blank_candidates.into_iter().skip(1) {
        if adopted.len() >= limit {
            break;
        }
        if let Ok(tab) = browser.attach_tab(&target_id).await {
            let clean = tab
                .eval_json(check_script)
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if clean {
                if default_task_mode {
                    let is_desktop = browser.host_info().kind.is_gemini_desktop();
                    let _ = ensure_task_mode(&tab, is_desktop).await;
                }
                adopted.push(tab);
            }
        }
    }
    adopted
}

async fn tab_is_alive(tab: &CdpTab) -> bool {
    tab.eval_json("document.readyState")
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| !s.is_empty()))
        .unwrap_or(false)
}

const COMPOSER_READY_SCRIPT: &str = r#"(() => {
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

async fn composer_is_ready(tab: &CdpTab) -> bool {
    matches!(tab.eval_json(COMPOSER_READY_SCRIPT).await, Ok(Value::Bool(true)))
}

async fn get_current_url(tab: &CdpTab) -> Result<String, BridgeError> {
    let val = tab.eval_json("window.location.href").await?;
    Ok(val.as_str().unwrap_or_default().to_string())
}

async fn wait_for_composer(tab: &CdpTab, deadline: Instant) -> Result<(), BridgeError> {
    let probe_script = r#"(() => {
        const sel = [
            'div.ql-editor[contenteditable="true"]',
            'rich-textarea [contenteditable="true"]',
            '[role="textbox"][contenteditable="true"]',
            'textarea'
        ];
        for (const s of sel) {
            const el = document.querySelector(s);
            if (el && el.offsetParent !== null) {
                return { ready: true, loginRequired: false, reason: '' };
            }
        }
        const host = window.location.hostname || '';
        const href = window.location.href || '';
        if (host.includes('accounts.google.com') || href.includes('/ServiceLogin') || href.includes('/signin')) {
            return {
                ready: false,
                loginRequired: true,
                reason: 'Redirected to Google Sign-In (' + host + '). Click「打开浏览器」to sign in.'
            };
        }
        if (document.readyState === 'complete') {
            const signInLink = document.querySelector('a[href*="accounts.google.com/ServiceLogin"], a[aria-label*="Sign in"], a[aria-label*="登录"], a[aria-label*="登入"]');
            if (signInLink && signInLink.offsetParent !== null) {
                return {
                    ready: false,
                    loginRequired: true,
                    reason: 'Gemini Web is signed out. Click「打开浏览器」to log into your Google account.'
                };
            }
        }
        return { ready: false, loginRequired: false, reason: '' };
    })()"#;

    let mut login_hits = 0usize;
    loop {
        if Instant::now() >= deadline {
            return Err(BridgeError::Timeout(
                "Timed out waiting for Gemini Web composer (check Chrome login)".into(),
            ));
        }
        match tab.eval_json(probe_script).await {
            Ok(val) => {
                if val.get("ready").and_then(|v| v.as_bool()).unwrap_or(false) {
                    return Ok(());
                }
                if val.get("loginRequired").and_then(|v| v.as_bool()).unwrap_or(false) {
                    login_hits += 1;
                    if login_hits >= 5 {
                        let reason = val
                            .get("reason")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Google account login required on Gemini Web")
                            .to_string();
                        return Err(BridgeError::LoginRequired(reason));
                    }
                } else {
                    login_hits = 0;
                }
            }
            Err(BridgeError::DriverUnavailable(msg)) => {
                return Err(BridgeError::DriverUnavailable(msg));
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

const VERIFY_TASK_MODE_JS: &str = r#"(() => {
    const isVisible = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
    const inSidebar = (el) => Boolean(el && el.closest(
        'conversations-list, side-navigation, mat-sidenav, nav, [role="navigation"], .conversation-items-container'
    ));

    // 1. Desktop Gemini.exe Task Mode composer folder chip / clear button (`probe.json` grounded)
    const folderChip = document.querySelector('button.folder-chip, .folder-chip, button.clear-folder-button, .clear-folder-button');
    if (isVisible(folderChip)) return true;

    // 2. Connected-folders banner (`关联文件夹` / `Connected folders`)
    const banners = Array.from(document.querySelectorAll('.gem-banner-container'));
    for (const b of banners) {
        if (!isVisible(b)) continue;
        const t = (b.innerText || '').trim();
        if (t.includes('关联文件夹') || t.toLowerCase().includes('connected folder')) return true;
    }

    // 3. Explicit folder picker button in composer
    const btns = Array.from(document.querySelectorAll('button, [role="button"]'));
    for (const btn of btns) {
        if (!isVisible(btn) || inSidebar(btn)) continue;
        const label = ((btn.getAttribute('aria-label') || '') + ' ' + (btn.innerText || '')).trim();
        const lower = label.toLowerCase();
        if (
            label === '文件夹'
            || label.includes('选择文件夹')
            || label.includes('移除附加的文件夹')
            || lower === 'folder'
            || lower.includes('select folder')
            || lower.includes('remove attached folder')
        ) {
            return true;
        }
    }

    // 4. Non-sidebar mode toggle (`任务` / `Task`) explicitly marked pressed/selected/checked
    const targets = ['任务', 'task', 'tasks'];
    const cleanLabel = (el) => {
        const clone = el.cloneNode(true);
        clone.querySelectorAll('mat-icon, .mat-icon, svg').forEach(n => n.remove());
        return (clone.innerText || el.getAttribute('aria-label') || '').trim().toLowerCase();
    };
    const toggles = Array.from(document.querySelectorAll(
        'button, [role="tab"], [role="radio"], mat-button-toggle, mat-chip'
    ));
    for (const el of toggles) {
        if (!isVisible(el) || inSidebar(el)) continue;
        const lbl = cleanLabel(el);
        if (targets.includes(lbl)) {
            const active = el.getAttribute('aria-pressed') === 'true'
                || el.getAttribute('aria-selected') === 'true'
                || el.getAttribute('aria-checked') === 'true'
                || el.classList.contains('mat-button-toggle-checked')
                || el.classList.contains('mdc-tab--active')
                || el.classList.contains('selected')
                || el.classList.contains('active');
            if (active) return true;
        }
    }
    return false;
})()"#;

async fn check_task_mode_verified(tab: &CdpTab) -> bool {
    tab.eval_json(VERIFY_TASK_MODE_JS)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Attempt to switch a new chat into Task mode (`任务` / `Task`) and verify real DOM activation.
/// Never false-positives on sidebar chat titles or unverified synthetic clicks.
async fn ensure_task_mode(tab: &CdpTab, is_gemini_desktop: bool) -> Result<bool, BridgeError> {
    if check_task_mode_verified(tab).await {
        return Ok(true);
    }

    let find_and_click_toggle = r#"(() => {
        const isVisible = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
        const inSidebar = (el) => Boolean(el && el.closest(
            'conversations-list, side-navigation, mat-sidenav, nav, [role="navigation"], .conversation-items-container'
        ));
        const targets = ['任务', 'task', 'tasks'];
        const cleanLabel = (el) => {
            const clone = el.cloneNode(true);
            clone.querySelectorAll('mat-icon, .mat-icon, svg').forEach(n => n.remove());
            return (clone.innerText || el.getAttribute('aria-label') || '').trim().toLowerCase();
        };

        const candidates = Array.from(document.querySelectorAll(
            'button, [role="button"], [role="tab"], [role="radio"], mat-button-toggle, mat-chip'
        ));
        for (const el of candidates) {
            if (!isVisible(el) || inSidebar(el)) continue;
            const lbl = cleanLabel(el);
            if (targets.includes(lbl)) {
                const rect = el.getBoundingClientRect();
                el.click();
                return {
                    found: true,
                    x: rect.left + rect.width / 2,
                    y: rect.top + rect.height / 2,
                    w: rect.width,
                    h: rect.height
                };
            }
        }

        const leaves = Array.from(document.querySelectorAll('span, div'));
        for (const el of leaves) {
            if (el.children.length > 0 || !isVisible(el) || inSidebar(el)) continue;
            const txt = (el.innerText || '').trim().toLowerCase();
            if (targets.includes(txt)) {
                const clickable = el.closest('button, [role="button"], [role="tab"], [role="radio"], mat-button-toggle') || el;
                if (inSidebar(clickable)) continue;
                const rect = clickable.getBoundingClientRect();
                clickable.click();
                return {
                    found: true,
                    x: rect.left + rect.width / 2,
                    y: rect.top + rect.height / 2,
                    w: rect.width,
                    h: rect.height
                };
            }
        }

        return { found: false };
    })()"#;

    // Poll up to 8 ticks on Gemini.exe desktop (where toggle may hydrate shortly after composer),
    // but only 1 quick check on Chrome/Edge Web so standard browser requests incur zero wasted sleep.
    let max_polls = if is_gemini_desktop { 8 } else { 1 };
    for attempt in 0..max_polls {
        if check_task_mode_verified(tab).await {
            return Ok(true);
        }

        let info = tab.eval_json(find_and_click_toggle).await.unwrap_or(Value::Null);
        let found = info.get("found").and_then(|v| v.as_bool()).unwrap_or(false);
        if found {
            tokio::time::sleep(Duration::from_millis(240)).await;
            if check_task_mode_verified(tab).await {
                return Ok(true);
            }

            // Fallback: dispatch trusted native CDP mouse click in case synthetic `.click()` was ignored.
            let w = info.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let h = info.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if w > 0.0 && h > 0.0 {
                if let (Some(x), Some(y)) = (
                    info.get("x").and_then(|v| v.as_f64()),
                    info.get("y").and_then(|v| v.as_f64()),
                ) {
                    let _ = tab.click_point(x, y).await;
                    tokio::time::sleep(Duration::from_millis(280)).await;
                    if check_task_mode_verified(tab).await {
                        return Ok(true);
                    }
                }
            }
        }

        if attempt + 1 < max_polls {
            tokio::time::sleep(Duration::from_millis(160)).await;
        }
    }

    Ok(check_task_mode_verified(tab).await)
}

/// Best-effort model tier & thinking-level sync in Gemini Web's mode picker.
/// Skips opening the menu completely (`0ms`) if the active picker label already matches.
async fn select_model_and_thinking(
    tab: &CdpTab,
    model: &str,
    thinking_level: Option<&str>,
) -> Result<(), BridgeError> {
    let keywords: Vec<&str> = match model {
        "gemini-4-helium" => vec!["Helium", "氦", "Fast", "快速"],
        "gemini-4-neon" => vec!["Neon", "Thinking", "Pro", "思考"],
        "gemini-4-hydrogen" => vec!["Hydrogen", "氢"],
        "gemini-4-carbon" => vec!["Carbon", "Ultra"],
        _ => Vec::new(),
    };

    if keywords.is_empty() && thinking_level.is_none() {
        return Ok(());
    }

    let kw_json = serde_json::to_string(&keywords).unwrap_or_else(|_| "[]".into());
    let thinking_json = serde_json::to_string(&thinking_level).unwrap_or_else(|_| "null".into());

    let script = format!(
        r#"(async () => {{
            const kws = {kw_json};
            const thinking = {thinking_json};
            const sleep = ms => new Promise(r => setTimeout(r, ms));
            const closeOverlays = async () => {{
                const menus = document.querySelectorAll('[role="menu"], [role="listbox"], .mat-mdc-menu-panel');
                const open = Array.from(menus).some(m => m.offsetParent !== null || m.getClientRects().length > 0);
                const bds = Array.from(document.querySelectorAll('.cdk-overlay-backdrop.cdk-overlay-backdrop-showing'));
                if (open || bds.length > 0) {{
                    document.dispatchEvent(new KeyboardEvent('keydown', {{ key: 'Escape', code: 'Escape', keyCode: 27, bubbles: true }}));
                    bds.forEach(b => b.click());
                    await sleep(25);
                }}
            }};
            const picker = document.querySelector('[data-test-id="bard-mode-menu-button"], bard-mode-switcher button[aria-haspopup="menu"], .input-area-container button[aria-haspopup="menu"], input-container button[aria-haspopup="menu"]');
            if (!picker) return false;

            const currentLabel = (picker.innerText || picker.getAttribute('aria-label') || '').trim().toLowerCase();
            const modelAlreadySelected = kws.length === 0 || kws.some(k => currentLabel.includes(k.toLowerCase()));
            if (modelAlreadySelected && !thinking) {{
                return true;
            }}

            picker.click();
            let items = [];
            for (let i = 0; i < 8; i++) {{
                await sleep(30);
                items = Array.from(document.querySelectorAll('.cdk-overlay-container [role="menuitem"], .cdk-overlay-container [role="option"], .cdk-overlay-container [role="menuitemradio"]'));
                if (items.length > 0) break;
            }}

            if (!modelAlreadySelected && kws.length > 0) {{
                for (const item of items) {{
                    const txt = (item.innerText || item.getAttribute('aria-label') || '').trim();
                    if (kws.some(k => txt.toLowerCase().includes(k.toLowerCase()))) {{
                        item.click();
                        await sleep(50);
                        break;
                    }}
                }}
            }}

            if (thinking) {{
                const map = {{ low: ['低', 'Low'], medium: ['中', 'Medium'], high: ['高', 'High'] }};
                const tKws = map[thinking.toLowerCase()] || [];
                const tItems = Array.from(document.querySelectorAll('.cdk-overlay-container [role="menuitem"], .cdk-overlay-container [role="radio"], .cdk-overlay-container button'));
                for (const item of tItems) {{
                    const txt = (item.innerText || '').trim();
                    if (tKws.some(k => txt === k || txt.includes(k))) {{
                        item.click();
                        await sleep(35);
                        break;
                    }}
                }}
            }}
            await closeOverlays();
            return true;
        }})()"#
    );

    let _ = tab.eval_json(&script).await;
    Ok(())
}

async fn count_model_responses(tab: &CdpTab) -> Result<usize, BridgeError> {
    let script = r#"(() => {
        const nodes = document.querySelectorAll('model-response, [data-message-author-role="model"]');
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
                let _ = tab
                    .eval_json(
                        r#"(async () => {
                            const sleep = ms => new Promise(r => setTimeout(r, ms));
                            for (let i = 0; i < 16; i++) {
                                await sleep(50);
                                if (document.querySelector('[data-test-id*="file"], .file-preview, button[aria-label*="Remove"], button[aria-label*="移除"]')) break;
                            }
                            return true;
                        })()"#,
                    )
                    .await;
                text_to_type = "Please read the attached prompt file completely and follow all instructions inside it.".to_string();
                temp_file = Some(tmp);
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    // Dismiss any stray CDK menu backdrop and focus the composer editor.
    let focus_script = r#"(() => {
        document.querySelectorAll('.cdk-overlay-backdrop.cdk-overlay-backdrop-showing').forEach(b => b.click());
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

    let inject_fallback_script = format!(
        r#"(() => {{
            const expected = {};
            const sel = 'div.ql-editor[contenteditable="true"], rich-textarea [contenteditable="true"], [role="textbox"][contenteditable="true"], textarea';
            const el = document.querySelector(sel);
            if (!el || el.offsetParent === null) return false;
            const cur = (el.tagName === 'TEXTAREA' ? el.value : (el.innerText || el.textContent || '')).trim();
            if (cur.length > 0) return true;
            el.focus();
            let ok = false;
            try {{ ok = document.execCommand('insertText', false, expected); }} catch (_) {{}}
            const after = (el.tagName === 'TEXTAREA' ? el.value : (el.innerText || el.textContent || '')).trim();
            if (!ok || after.length === 0) {{
                if (el.tagName === 'TEXTAREA') {{ el.value = expected; }} else {{ el.textContent = expected; }}
                el.dispatchEvent(new InputEvent('input', {{ bubbles: true, data: expected, inputType: 'insertText' }}));
            }}
            return true;
        }})()"#,
        serde_json::to_string(&text_to_type).unwrap_or_else(|_| "\"\"".to_string())
    );
    let _ = tab.eval_json(&inject_fallback_script).await;

    // Fast micro-polled click & composer-clear check inside a single in-page Promise (~35-70ms happy path).
    let fast_submit_script = r#"(async () => {
        const sleep = ms => new Promise(r => setTimeout(r, ms));
        const editorSel = 'div.ql-editor[contenteditable="true"], rich-textarea [contenteditable="true"], [role="textbox"][contenteditable="true"], textarea';
        const getEditorText = () => {
            const el = document.querySelector(editorSel);
            if (!el || el.offsetParent === null) return '';
            return (el.tagName === 'TEXTAREA' ? el.value : (el.innerText || el.textContent || '')).trim();
        };
        const isEnabled = (btn) =>
            btn &&
            btn.offsetParent !== null &&
            !btn.disabled &&
            btn.getAttribute('aria-disabled') !== 'true';

        const selectors = [
            'button.send-button',
            'button[data-test-id*="send"]',
            'button[aria-label*="Send"]',
            'button[aria-label*="发送"]',
            'button[aria-label*="提交"]',
            'button[mattooltip*="Send"]',
            'button[mattooltip*="发送"]',
            'button:has(mat-icon[fonticon="send"])',
            'button:has(mat-icon[fonticon="arrow_upward"])'
        ];

        const findBtn = () => {
            for (const s of selectors) {
                try {
                    const btn = document.querySelector(s);
                    if (isEnabled(btn)) return btn;
                } catch (_) {}
            }
            const ed = document.querySelector(editorSel);
            const box = ed && (ed.closest('input-container, .input-area-container, form, .text-input-field') || ed.parentElement?.parentElement?.parentElement);
            if (box) {
                const btns = Array.from(box.querySelectorAll('button')).filter(isEnabled);
                if (btns.length > 0) {
                    btns.sort((a, b) => b.getBoundingClientRect().right - a.getBoundingClientRect().right);
                    return btns[0];
                }
            }
            return null;
        };

        let target = null;
        for (let i = 0; i < 10; i++) {
            target = findBtn();
            if (target) break;
            await sleep(20);
        }
        if (!target) return { submitted: false, clicked: false };

        const rect = target.getBoundingClientRect();
        target.click();

        for (let i = 0; i < 8; i++) {
            await sleep(22);
            if (getEditorText().length === 0) {
                return { submitted: true, clicked: true };
            }
        }
        return {
            submitted: false,
            clicked: true,
            x: rect.left + rect.width / 2,
            y: rect.top + rect.height / 2
        };
    })()"#;

    let wait_composer_clear = r#"(async () => {
        const sleep = ms => new Promise(r => setTimeout(r, ms));
        const sel = 'div.ql-editor[contenteditable="true"], rich-textarea [contenteditable="true"], [role="textbox"][contenteditable="true"], textarea';
        for (let i = 0; i < 8; i++) {
            const el = document.querySelector(sel);
            const txt = el && el.offsetParent !== null
                ? (el.tagName === 'TEXTAREA' ? el.value : (el.innerText || el.textContent || '')).trim()
                : '';
            if (txt.length === 0) return true;
            await sleep(30);
        }
        return false;
    })()"#;

    let mut submitted = false;
    for attempt in 0..4 {
        let info = tab.eval_json(fast_submit_script).await.unwrap_or(Value::Null);
        if info.get("submitted").and_then(|v| v.as_bool()).unwrap_or(false) {
            submitted = true;
            break;
        }

        // Fallback 1: Trusted native CDP mouse click if Angular ignored synthetic `.click()`.
        if let (Some(x), Some(y)) = (
            info.get("x").and_then(|v| v.as_f64()),
            info.get("y").and_then(|v| v.as_f64()),
        ) {
            let _ = tab.click_point(x, y).await;
            let cleared = tab
                .eval_json(wait_composer_clear)
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if cleared {
                submitted = true;
                break;
            }
        }

        // Fallback 2: Trusted native CDP Enter key directly to focused composer.
        let _ = tab.eval_json(focus_script_keep_text()).await;
        let _ = tab.press_enter().await;
        let cleared = tab
            .eval_json(wait_composer_clear)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if cleared {
            submitted = true;
            break;
        }
        debug!("submit_prompt retry {}/4: composer still holds text", attempt + 1);
    }

    if let Some(p) = temp_file {
        let _ = std::fs::remove_file(p);
    }
    if !submitted {
        return Err(BridgeError::CaptureFailed(
            "Could not submit prompt on Gemini Web (send button and Enter did not clear composer)".into(),
        ));
    }
    Ok(())
}

fn focus_script_keep_text() -> &'static str {
    r#"(() => {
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
                return true;
            }
        }
        return false;
    })()"#
}

async fn stop_generation(tab: &CdpTab) {
    let script = r#"(() => {
        const stopBtn = document.querySelector(
            'button[aria-label*="Stop"], button[aria-label*="停止"], button.stop-button, button[mattooltip*="Stop"], button[mattooltip*="停止"]'
        );
        if (stopBtn && stopBtn.offsetParent !== null) {
            stopBtn.click();
            return true;
        }
        return false;
    })()"#;
    let _ = tab.eval_json(script).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
}

fn is_markdown_syntax_noise(c: char) -> bool {
    matches!(c, '*' | '_' | '`' | '~' | '#') || c.is_whitespace()
}

/// Compute incremental text suffix when Gemini Web's Markdown DOM grows or re-renders inline formatting
/// (e.g. `Hello **SSE_OK` -> `Hello SSE_OK world` when closing `**` hydrates into `<strong>`).
pub(crate) fn compute_stream_delta(emitted: &str, current: &str) -> Option<String> {
    if current.is_empty() || current == emitted {
        return None;
    }
    if emitted.is_empty() {
        return Some(current.to_string());
    }
    if let Some(rest) = current.strip_prefix(emitted) {
        return (!rest.is_empty()).then(|| rest.to_string());
    }

    let lcp = emitted
        .char_indices()
        .zip(current.char_indices())
        .take_while(|((_, ca), (_, cb))| ca == cb)
        .map(|((idx, ch), _)| idx + ch.len_utf8())
        .last()
        .unwrap_or(0);
    let rem_emitted = &emitted[lcp..];
    if !rem_emitted.is_empty() {
        if let Some(pos) = current[lcp..].find(rem_emitted) {
            let tail_start = lcp + pos + rem_emitted.len();
            let tail = &current[tail_start..];
            return (!tail.is_empty()).then(|| tail.to_string());
        }
    }

    // Align by non-formatting content characters after `lcp` so vanished `**`/`\`` markers
    // never cause dropped or duplicated UTF-8 characters.
    let mut remaining_content_to_skip = rem_emitted
        .chars()
        .filter(|c| !is_markdown_syntax_noise(*c))
        .count();

    let cut = if remaining_content_to_skip == 0 {
        lcp
    } else {
        let mut cut_idx = current.len();
        for (rel_idx, ch) in current[lcp..].char_indices() {
            if !is_markdown_syntax_noise(ch) {
                remaining_content_to_skip -= 1;
                if remaining_content_to_skip == 0 {
                    cut_idx = lcp + rel_idx + ch.len_utf8();
                    break;
                }
            }
        }
        cut_idx
    };

    if cut < current.len() {
        let tail = &current[cut..];
        if !tail.is_empty() {
            return Some(tail.to_string());
        }
    }
    None
}

/// Event-driven DOM MutationObserver streamer & fast-settle completion detector.
/// - Excludes `<model-thoughts>` containers so internal thinking never leaks into answer deltas.
/// - Uses `setTimeout(..., 16)` rather than `requestAnimationFrame` so background tabs never stall.
/// - Settles within ~140ms once the Stop button disappears (down from 1,050-1,400ms fixed polling).
#[allow(clippy::too_many_arguments)]
async fn wait_for_reply_stream(
    tab: &CdpTab,
    prev_reply_count: usize,
    turn_started: Instant,
    deadline: Instant,
    delta_tx: Option<&mpsc::UnboundedSender<String>>,
    emitted_any: &mut bool,
    account_id: &str,
    model: &str,
    permission_broker: &Arc<PermissionBroker>,
    permission_mode: PermissionMode,
    session_key: Option<&str>,
) -> Result<(String, Option<u64>, Vec<PermissionAuditEntry>), BridgeError> {
    let mut saw_generating = false;
    let mut last_text = String::new();
    let mut emitted_text = String::new();
    let mut ttft_ms: Option<u64> = None;
    let mut handled_fingerprints: HashMap<u64, Instant> = HashMap::new();
    let mut turn_audits: Vec<PermissionAuditEntry> = Vec::new();

    loop {
        if Instant::now() >= deadline {
            return Err(BridgeError::Timeout(
                "Timed out waiting for Gemini Web response".into(),
            ));
        }

        if let Some(tx) = delta_tx {
            if tx.is_closed() {
                debug!("SSE client disconnected mid-generation; clicking Stop on tab {}", tab.target_id);
                stop_generation(tab).await;
                return Ok((last_text, ttft_ms, turn_audits));
            }
        }

        let last_utf16_len = last_text.encode_utf16().count();
        let settle_ms: u64 = if saw_generating { 140 } else { 240 };

        let step_script = format!(
            r#"(async () => {{
                const prevCount = {prev_reply_count};
                const lastLen = {last_utf16_len};
                const settleMs = {settle_ms};

                const isVis = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
                const isBtnEnabled = (btn) => Boolean(
                    btn && isVis(btn) && !btn.disabled && btn.getAttribute('aria-disabled') !== 'true'
                );
                const ALLOW_WORDS = ['允许', '批准', '确认', '继续', 'allow', 'approve', 'confirm', 'continue'];
                const DENY_WORDS = ['跳过', '拒绝', '取消', 'skip', 'deny', 'cancel'];

                const cleanBtnLabel = (btn) => {{
                    const c = btn.cloneNode(true);
                    c.querySelectorAll('mat-icon, .mat-icon, svg').forEach(n => n.remove());
                    return ((c.innerText || btn.getAttribute('aria-label') || '')).trim();
                }};

                const inspectPermissionCard = (scopeRoot) => {{
                    if (!scopeRoot) return null;
                    const banners = Array.from(scopeRoot.querySelectorAll('.gem-banner-container'))
                        .filter(b => isVis(b) && !b.closest('conversations-list, side-navigation, mat-sidenav, nav, [role="navigation"]'));
                    for (let i = banners.length - 1; i >= 0; i--) {{
                        const banner = banners[i];
                        const primaryBtn = banner.querySelector('.primary-button button');
                        const secondaryBtn = banner.querySelector('.secondary-button button');
                        let allowBtn = isBtnEnabled(primaryBtn) ? primaryBtn : null;
                        let denyBtn = isBtnEnabled(secondaryBtn) ? secondaryBtn : null;

                        if (!allowBtn || !denyBtn) {{
                            const allBtns = Array.from(banner.querySelectorAll('button, [role="button"]')).filter(isBtnEnabled);
                            for (const b of allBtns) {{
                                const lbl = cleanBtnLabel(b);
                                const low = lbl.toLowerCase();
                                if (!allowBtn && (ALLOW_WORDS.includes(lbl) || ALLOW_WORDS.includes(low))) allowBtn = b;
                                if (!denyBtn && (DENY_WORDS.includes(lbl) || DENY_WORDS.includes(low))) denyBtn = b;
                            }}
                        }}

                        if (!allowBtn && !denyBtn) continue;

                        const titleEl = banner.querySelector('.header-text');
                        const bodyEl = banner.querySelector('.body-row');
                        const title = (titleEl ? (titleEl.innerText || '') : '').trim();
                        const summary = (bodyEl ? (bodyEl.innerText || '') : (banner.innerText || '')).trim();
                        const aRect = allowBtn ? allowBtn.getBoundingClientRect() : null;
                        const dRect = denyBtn ? denyBtn.getBoundingClientRect() : null;

                        return {{
                            title,
                            summary,
                            hasAllow: Boolean(allowBtn),
                            hasDeny: Boolean(denyBtn),
                            allowLabel: allowBtn ? cleanBtnLabel(allowBtn) : '允许',
                            denyLabel: denyBtn ? cleanBtnLabel(denyBtn) : '跳过',
                            allowX: aRect ? aRect.left + aRect.width / 2 : 0,
                            allowY: aRect ? aRect.top + aRect.height / 2 : 0,
                            allowW: aRect ? aRect.width : 0,
                            allowH: aRect ? aRect.height : 0,
                            denyX: dRect ? dRect.left + dRect.width / 2 : 0,
                            denyY: dRect ? dRect.top + dRect.height / 2 : 0,
                            denyW: dRect ? dRect.width : 0,
                            denyH: dRect ? dRect.height : 0
                        }};
                    }}
                    return null;
                }};

                const readAlerts = () => {{
                    const nodes = Array.from(document.querySelectorAll(
                        '[role="alert"], [role="dialog"], .mat-mdc-snack-bar-container, .mdc-snackbar__label, .error-message, .limit-banner, .upsell-banner'
                    ));
                    const msgs = [];
                    for (const n of nodes) {{
                        if (n.offsetParent === null && n.getClientRects().length === 0) continue;
                        const t = (n.innerText || n.textContent || '').trim();
                        if (t.length > 0 && t.length < 400) msgs.push(t);
                    }}
                    return msgs.join(' | ');
                }};

                const readSnapshot = () => {{
                    const stopEl = document.querySelector(
                        'button[aria-label*="Stop"], button[aria-label*="停止"], button.stop-button, mat-icon[fonticon="stop"], [data-mat-icon-name="stop"], button[mattooltip*="Stop"], button[mattooltip*="停止"]'
                    );
                    const stopBtn = stopEl && (stopEl.closest('button') || stopEl);
                    const responses = Array.from(document.querySelectorAll('model-response, [data-message-author-role="model"]'));
                    const count = responses.length;
                    const hasNew = count > prevCount;
                    let text = '';
                    let thinkingActive = false;
                    let waitingInput = false;
                    let pendingCard = null;

                    const statusNodes = Array.from(document.querySelectorAll('.processing-state-agent-working-header, .state-header.status-container'));
                    for (const st of statusNodes) {{
                        if (!isVis(st)) continue;
                        const stTxt = (st.innerText || st.getAttribute('aria-label') || '').trim();
                        const low = stTxt.toLowerCase();
                        if (stTxt.includes('正在等待你输入') || low.includes('waiting for your input') || low.includes('waiting for input')) {{
                            waitingInput = true;
                        }}
                    }}

                    if (hasNew && count > 0) {{
                        const last = responses[count - 1];
                        const spin = last.querySelector('mat-progress-spinner, [aria-busy="true"], .thinking-indicator');
                        if (spin && spin.offsetParent !== null) thinkingActive = true;

                        pendingCard = inspectPermissionCard(last);

                        const candidates = Array.from(last.querySelectorAll('.markdown, message-content, .model-response-text'))
                            .filter(el => !el.closest('model-thoughts, .thoughts-container, [data-test-id*="thought"], .gem-banner-container'));
                        const hasThoughts = Boolean(last.querySelector('model-thoughts, .thoughts-container, [data-test-id*="thought"]'));
                        const hasBanner = Boolean(last.querySelector('.gem-banner-container'));
                        const body = candidates[0] || ((hasThoughts || hasBanner) ? null : last);

                        if (body) {{
                            const clone = body.cloneNode(true);
                            clone.querySelectorAll('model-thoughts, .thoughts-container, [data-test-id*="thought"], .gem-banner-container, .processing-state-agent-working-header, .state-header').forEach(n => n.remove());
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
                    }} else if (waitingInput) {{
                        const chatRoot = document.querySelector('chat-window, main') || document.body;
                        pendingCard = inspectPermissionCard(chatRoot);
                    }}

                    const generating = Boolean((stopBtn && stopBtn.offsetParent !== null) || thinkingActive);
                    const alertText = (!hasNew || !generating) ? readAlerts() : '';
                    return {{ generating, waitingInput, pendingCard, count, hasNew, text, alertText }};
                }};

                const snap0 = readSnapshot();
                if (snap0.pendingCard) {{
                    return {{ ...snap0, settled: false }};
                }}
                if (snap0.alertText.length > 0 && !snap0.hasNew) {{
                    return {{ ...snap0, settled: false }};
                }}
                if (snap0.hasNew && snap0.text.length > 0 && snap0.text.length !== lastLen) {{
                    return {{ ...snap0, settled: false }};
                }}

                const root = document.querySelector('chat-window, main') || document.body;

                if (snap0.hasNew && !snap0.generating && !snap0.waitingInput && !snap0.pendingCard && snap0.text.length > 0) {{
                    return await new Promise(resolve => {{
                        let done = false;
                        const finish = (settled) => {{
                            if (done) return;
                            done = true;
                            obs.disconnect();
                            clearTimeout(timer);
                            resolve({{ ...readSnapshot(), settled }});
                        }};
                        const obs = new MutationObserver(() => {{
                            const s = readSnapshot();
                            if (s.generating || s.waitingInput || s.pendingCard || s.text.length !== snap0.text.length || s.text !== snap0.text) {{
                                finish(false);
                            }}
                        }});
                        obs.observe(root, {{ childList: true, subtree: true, characterData: true }});
                        const timer = setTimeout(() => {{
                            const s = readSnapshot();
                            const ok = s.hasNew && !s.generating && !s.waitingInput && !s.pendingCard && s.text.length > 0 && s.text === snap0.text;
                            finish(ok);
                        }}, settleMs);
                    }});
                }}

                return await new Promise(resolve => {{
                    let done = false;
                    let pending = false;
                    const finish = () => {{
                        if (done) return;
                        done = true;
                        obs.disconnect();
                        clearTimeout(timer);
                        resolve({{ ...readSnapshot(), settled: false }});
                    }};
                    const check = () => {{
                        pending = false;
                        if (done) return;
                        const s = readSnapshot();
                        if (s.pendingCard || (s.hasNew && s.text.length > 0 && s.text.length !== lastLen) || (s.hasNew && !s.generating && !s.waitingInput && s.text.length > 0)) {{
                            finish();
                        }}
                    }};
                    const obs = new MutationObserver(() => {{
                        if (!pending) {{
                            pending = true;
                            setTimeout(check, 16);
                        }}
                    }});
                    obs.observe(root, {{ childList: true, subtree: true, characterData: true }});
                    const timer = setTimeout(finish, 240);
                }});
            }})()"#
        );

        let state = tab.eval_json(&step_script).await?;
        let generating = state
            .get("generating")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let waiting_input = state
            .get("waitingInput")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let has_new = state
            .get("hasNew")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let settled = state
            .get("settled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let text = state
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let alert_text = state
            .get("alertText")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if !alert_text.is_empty() {
            if let Some((reason, reset_hint, cooldown_secs)) = detect_quota_exhaustion(alert_text) {
                return Err(BridgeError::QuotaExhausted {
                    account_id: account_id.to_string(),
                    model: model.to_string(),
                    reason,
                    reset_hint,
                    cooldown_secs,
                });
            }
        }

        if generating {
            saw_generating = true;
        }

        // Stream any prose already emitted BEFORE the permission card so TTFT stays fast.
        if has_new && !text.is_empty() {
            if ttft_ms.is_none() {
                ttft_ms = Some(turn_started.elapsed().as_millis() as u64);
            }
            if let Some(tx) = delta_tx {
                if let Some(delta) = compute_stream_delta(&emitted_text, &text) {
                    let _ = tx.send(delta);
                    *emitted_any = true;
                    emitted_text = text.clone();
                }
            }
            last_text = text.clone();
        }

        // Intercept active Gemini permission confirmation card (`.gem-banner-container`).
        if let Some(card_val) = state.get("pendingCard").filter(|v| v.is_object()) {
            let title = card_val
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let summary = card_val
                .get("summary")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let allow_label = card_val
                .get("allowLabel")
                .and_then(|v| v.as_str())
                .unwrap_or("允许")
                .to_string();
            let deny_label = card_val
                .get("denyLabel")
                .and_then(|v| v.as_str())
                .unwrap_or("跳过")
                .to_string();

            let prompt = build_permission_prompt(
                prev_reply_count,
                session_key.map(String::from),
                &tab.target_id,
                title,
                summary,
                allow_label,
                deny_label,
            );

            let in_cooldown = handled_fingerprints
                .get(&prompt.fingerprint)
                .map(|ts| ts.elapsed() < Duration::from_millis(FINGERPRINT_COOLDOWN_MS))
                .unwrap_or(false);

            if in_cooldown {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }

            if turn_audits.len() >= MAX_AUTO_APPROVALS_PER_TURN {
                return Err(BridgeError::Blocked {
                    reason: "permission_circuit_breaker".to_string(),
                    detail: format!(
                        "单轮自动处理权限卡片超过熔断上限 ({} 次): {} - {}",
                        MAX_AUTO_APPROVALS_PER_TURN, prompt.title, prompt.summary
                    ),
                });
            }

            let decision = permission_broker
                .resolve(permission_mode, prompt.clone(), deadline)
                .await?;

            let click_method =
                actuate_permission_card_click(tab, prev_reply_count, decision, card_val).await;
            handled_fingerprints.insert(prompt.fingerprint, Instant::now());
            saw_generating = true;

            let audit = PermissionAuditEntry {
                id: prompt.id.clone(),
                ts: now_unix_ts(),
                session_key: prompt.session_key.clone(),
                mode: permission_mode.as_str().to_string(),
                decision: decision.as_str().to_string(),
                kind: prompt.kind.as_str().to_string(),
                title: prompt.title.clone(),
                summary: prompt.summary.clone(),
                targets: prompt.targets.clone(),
                click_method: click_method.to_string(),
            };
            info!(
                mode = %permission_mode.as_str(),
                decision = %decision.as_str(),
                kind = %prompt.kind.as_str(),
                title = %prompt.title,
                targets = ?prompt.targets,
                method = %click_method,
                "⚡ Permission confirmation card handled"
            );
            permission_broker.record_audit(audit.clone()).await;
            turn_audits.push(audit);
            continue;
        }

        if text.contains("I encountered an error doing what you asked") {
            return Err(BridgeError::CaptureFailed(
                "Gemini Web returned generic error ('I encountered an error doing what you asked')".into(),
            ));
        }

        // Check short model reply error messages for quota exhaustion before streaming them out.
        if has_new && !generating && !waiting_input && text.len() < 320 {
            if let Some((reason, reset_hint, cooldown_secs)) = detect_quota_exhaustion(&text) {
                return Err(BridgeError::QuotaExhausted {
                    account_id: account_id.to_string(),
                    model: model.to_string(),
                    reason,
                    reset_hint,
                    cooldown_secs,
                });
            }
        }

        if settled && has_new && !generating && !waiting_input && !text.is_empty() {
            if let Some(tx) = delta_tx {
                if let Some(delta) = compute_stream_delta(&emitted_text, &text) {
                    let _ = tx.send(delta);
                    *emitted_any = true;
                }
            }
            return Ok((text, ttft_ms, turn_audits));
        }

        // Brief 18ms coalesce yield while actively streaming tokens so rapid character
        // mutations batch smoothly without saturating the CDP WebSocket.
        if has_new && generating && !last_text.is_empty() {
            tokio::time::sleep(Duration::from_millis(18)).await;
        }
    }
}

/// Click `允许` (`Allow`) or `跳过` (`Skip`) on the latest active `.gem-banner-container`,
/// falling back to a trusted native CDP mouse click (`click_point`) if Angular ignores `.click()`.
async fn actuate_permission_card_click(
    tab: &CdpTab,
    prev_reply_count: usize,
    decision: PermissionDecision,
    card_val: &Value,
) -> &'static str {
    let want_allow = decision == PermissionDecision::Allow;
    let click_js = format!(
        r#"(() => {{
            const prevCount = {prev_reply_count};
            const wantAllow = {want_allow};
            const isVis = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
            const isBtnEnabled = (btn) => Boolean(
                btn && isVis(btn) && !btn.disabled && btn.getAttribute('aria-disabled') !== 'true'
            );
            const ALLOW_WORDS = ['允许', '批准', '确认', '继续', 'allow', 'approve', 'confirm', 'continue'];
            const DENY_WORDS = ['跳过', '拒绝', '取消', 'skip', 'deny', 'cancel'];
            const cleanBtnLabel = (btn) => {{
                const c = btn.cloneNode(true);
                c.querySelectorAll('mat-icon, .mat-icon, svg').forEach(n => n.remove());
                return ((c.innerText || btn.getAttribute('aria-label') || '')).trim();
            }};

            const responses = Array.from(document.querySelectorAll('model-response, [data-message-author-role="model"]'));
            const scope = (responses.length > prevCount && responses.length > 0)
                ? responses[responses.length - 1]
                : (document.querySelector('chat-window, main') || document.body);
            const banners = Array.from(scope.querySelectorAll('.gem-banner-container'))
                .filter(b => isVis(b) && !b.closest('conversations-list, side-navigation, mat-sidenav, nav, [role="navigation"]'));

            for (let i = banners.length - 1; i >= 0; i--) {{
                const banner = banners[i];
                let target = wantAllow
                    ? banner.querySelector('.primary-button button')
                    : banner.querySelector('.secondary-button button');
                if (!isBtnEnabled(target)) {{
                    target = null;
                    const words = wantAllow ? ALLOW_WORDS : DENY_WORDS;
                    const allBtns = Array.from(banner.querySelectorAll('button, [role="button"]')).filter(isBtnEnabled);
                    for (const b of allBtns) {{
                        const lbl = cleanBtnLabel(b);
                        if (words.includes(lbl) || words.includes(lbl.toLowerCase())) {{
                            target = b;
                            break;
                        }}
                    }}
                }}
                if (target) {{
                    target.click();
                    return true;
                }}
            }}
            return false;
        }})()"#
    );

    let check_still_open_js = format!(
        r#"(() => {{
            const prevCount = {prev_reply_count};
            const isVis = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
            const isBtnEnabled = (btn) => Boolean(
                btn && isVis(btn) && !btn.disabled && btn.getAttribute('aria-disabled') !== 'true'
            );
            const responses = Array.from(document.querySelectorAll('model-response, [data-message-author-role="model"]'));
            const scope = (responses.length > prevCount && responses.length > 0)
                ? responses[responses.length - 1]
                : (document.querySelector('chat-window, main') || document.body);
            const banners = Array.from(scope.querySelectorAll('.gem-banner-container'))
                .filter(b => isVis(b) && !b.closest('conversations-list, side-navigation, mat-sidenav, nav, [role="navigation"]'));
            if (banners.length === 0) return false;
            const last = banners[banners.length - 1];
            const p = last.querySelector('.primary-button button');
            const s = last.querySelector('.secondary-button button');
            return isBtnEnabled(p) || isBtnEnabled(s);
        }})()"#
    );

    let _ = tab.eval_json(&click_js).await;
    tokio::time::sleep(Duration::from_millis(220)).await;
    let still_open = tab
        .eval_json(&check_still_open_js)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !still_open {
        return "dom_click";
    }

    let (x_key, y_key, w_key, h_key) = if want_allow {
        ("allowX", "allowY", "allowW", "allowH")
    } else {
        ("denyX", "denyY", "denyW", "denyH")
    };
    let w = card_val.get(w_key).and_then(|v| v.as_f64()).unwrap_or(0.0);
    let h = card_val.get(h_key).and_then(|v| v.as_f64()).unwrap_or(0.0);
    if w > 0.0 && h > 0.0 {
        if let (Some(x), Some(y)) = (
            card_val.get(x_key).and_then(|v| v.as_f64()),
            card_val.get(y_key).and_then(|v| v.as_f64()),
        ) {
            let _ = tab.click_point(x, y).await;
            tokio::time::sleep(Duration::from_millis(240)).await;
            return "cdp_mouse";
        }
    }

    "dom_click_unconfirmed"
}

async fn probe_tab_identity_dom(tab: &CdpTab) -> Result<Value, BridgeError> {
    let script = r#"(() => {
        const emailRegex = /[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}/;
        let email = '';
        const candidates = Array.from(document.querySelectorAll(
            'a[aria-label*="@"], button[aria-label*="@"], [data-email], img[alt*="@"], [aria-label*="Google Account"], [aria-label*="Google 账号"], [aria-label*="Google 帳戶"]'
        ));
        for (const el of candidates) {
            const raw = (el.getAttribute('data-email') || el.getAttribute('aria-label') || el.getAttribute('alt') || el.innerText || '');
            const m = raw.match(emailRegex);
            if (m) { email = m[0]; break; }
        }
        let planTier = '';
        const bodyText = (document.body?.innerText || '').slice(0, 4000);
        if (/\bGemini\s+Ultra\b|\bAI\s+Ultra\b/i.test(bodyText)) planTier = 'Ultra';
        else if (/\bGemini\s+Advanced\b|\bGemini\s+Pro\b|\bAI\s+Pro\b/i.test(bodyText)) planTier = 'Pro';
        else planTier = 'Standard';
        return { email, planTier };
    })()"#;
    tab.eval_json(script).await
}

async fn probe_tab_quota_dom(tab: &CdpTab) -> Result<Value, BridgeError> {
    let script = r#"(async () => {
        const sleep = ms => new Promise(r => setTimeout(r, ms));
        const emailRegex = /[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}/;
        let email = '';
        const idNodes = Array.from(document.querySelectorAll(
            'a[aria-label*="@"], button[aria-label*="@"], [data-email], img[alt*="@"], [aria-label*="Google Account"], [aria-label*="Google 账号"], [aria-label*="Google 帳戶"]'
        ));
        for (const el of idNodes) {
            const raw = (el.getAttribute('data-email') || el.getAttribute('aria-label') || el.getAttribute('alt') || el.innerText || '');
            const m = raw.match(emailRegex);
            if (m) { email = m[0]; break; }
        }

        let planTier = 'Standard';
        const headerText = (document.body?.innerText || '').slice(0, 5000);
        if (/\bGemini\s+Ultra\b|\bAI\s+Ultra\b/i.test(headerText)) planTier = 'Ultra';
        else if (/\bGemini\s+Advanced\b|\bGemini\s+Pro\b|\bAI\s+Pro\b/i.test(headerText)) planTier = 'Pro';

        const banners = [];
        const alertNodes = Array.from(document.querySelectorAll(
            '[role="alert"], .mat-mdc-snack-bar-container, .gem-banner-container, .limit-banner, .upsell-banner'
        ));
        for (const n of alertNodes) {
            if (n.offsetParent === null && n.getClientRects().length === 0) continue;
            const t = (n.innerText || n.textContent || '').trim();
            if (t.length > 0 && t.length < 300) banners.push(t);
        }

        const models = [];
        const mapModelId = (txt) => {
            const low = txt.toLowerCase();
            if (low.includes('carbon') || low.includes('ultra')) return 'gemini-4-carbon';
            if (low.includes('hydrogen') || txt.includes('氢')) return 'gemini-4-hydrogen';
            if (low.includes('neon') || low.includes('thinking') || low.includes('pro') || txt.includes('思考')) return 'gemini-4-neon';
            if (low.includes('helium') || low.includes('fast') || low.includes('flash') || txt.includes('快速') || txt.includes('氦')) return 'gemini-4-helium';
            return 'unknown';
        };

        const picker = document.querySelector('[data-test-id="bard-mode-menu-button"], button[aria-haspopup="menu"]');
        if (picker) {
            picker.click();
            let items = [];
            for (let i = 0; i < 8; i++) {
                await sleep(40);
                items = Array.from(document.querySelectorAll('[role="menuitem"], [role="option"], [role="menuitemradio"]'));
                if (items.length > 0) break;
            }
            for (const item of items) {
                const raw = (item.innerText || item.getAttribute('aria-label') || '').trim();
                if (!raw) continue;
                const lines = raw.split(/\r?\n/).map(s => s.trim()).filter(Boolean);
                const label = lines[0] || raw;
                const note = lines.slice(1).join(' · ');
                const disabled = item.disabled || item.getAttribute('aria-disabled') === 'true' || item.classList.contains('mat-mdc-menu-item-disabled');
                const lowFull = raw.toLowerCase();
                const limited = disabled
                    || lowFull.includes('limit')
                    || lowFull.includes('quota')
                    || lowFull.includes('upgrade')
                    || raw.includes('上限')
                    || raw.includes('限额')
                    || raw.includes('升级');
                models.push({
                    modelId: mapModelId(raw),
                    label,
                    status: disabled ? 'disabled' : (limited ? 'limited' : 'available'),
                    note: note || ''
                });
            }
            // Close menu cleanly
            document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
        }

        return { email, planTier, banners, models };
    })()"#;
    tab.eval_json(script).await
}
