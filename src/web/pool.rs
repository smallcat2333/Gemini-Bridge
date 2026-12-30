use crate::error::BridgeError;
use crate::protocol::now_unix_ts;
use crate::web::accounts::{
    detect_quota_exhaustion, AccountConfig, AccountManager, AccountQuotaReport, AccountSnapshot,
    AccountStatus, AccountTarget, ModelQuotaEntry, QuotaPatrolConfig, QuotaPatrolStatus,
    SchedulingStrategy,
};
use crate::web::cdp_client::{CdpBrowser, CdpTab};
use crate::web::magpie_usage::estimate_tokens;
use crate::web::multimodal::AttachmentBatch;
use crate::web::permissions::{
    build_permission_prompt, PermissionAuditEntry, PermissionBroker, PermissionDecision,
    PermissionMode, FINGERPRINT_COOLDOWN_MS, MAX_AUTO_APPROVALS_PER_TURN,
};
use crate::web::stall::{
    clear_stalled_turn_via_new_chat, effective_stall_timeout_secs,
    evaluate_triple_dom_verification, normalize_dom_probe_text, should_fire_temp_chat_cdp_fallback,
    stop_generation_for_cancel, stop_generation_reliable, try_click_continue_button,
    try_click_regenerate_button, DomProgressSnapshot, DomProgressTracker, MaybeSentVerdict,
    SendConfirmEvidence, SendDispatchMethod, SendDomBaseline, SendDomVerificationSnapshot,
    SendState, SendStateMachine, WaitStreamOutcome,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Mutex, Notify, Semaphore};
use tracing::{debug, info, warn};
use uuid::Uuid;

/// Hard upper bound on managed browser tabs to avoid triggering Google anti-bot (/sorry/).
pub const MAX_MANAGED_TABS: usize = 3;
const STARTUP_JITTER_MIN_MS: u64 = 1_000;
const STARTUP_JITTER_MAX_MS: u64 = 3_000;
const TAB_OPEN_JITTER_MIN_MS: u64 = 1_000;
const TAB_OPEN_JITTER_MAX_MS: u64 = 3_000;
const PATROL_INTERVAL_SECS: u64 = 15;
const CAPTCHA_COOLDOWN_SECS: u64 = 60;
const SESSION_IDLE_TTL_SECS: u64 = 30 * 60;
const MAX_TRACKED_SESSIONS: usize = 64;
const TEMP_CHAT_CDP_FALLBACK_DEBOUNCE_MS: u64 = 950;
const SUBMIT_COMPOSER_CLEAR_WINDOW_MS: u64 = 1250;
const TRIPLE_DOM_VERIFY_SAMPLES: usize = 3;
const TRIPLE_DOM_VERIFY_INTERVAL_MS: u64 = 160;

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
    /// Maximum number of tabs generating concurrently (capped at `MAX_MANAGED_TABS = 3`).
    pub max_concurrency: usize,
    /// Maximum reusable tabs kept warm in the pool (capped at `MAX_MANAGED_TABS = 3`).
    pub max_idle_tabs: usize,
    /// Minimum stagger interval between two tab send actions (ms).
    pub min_interval_ms: u64,
    /// Maximum time a request waits for a concurrency slot + turn completion (secs).
    pub request_timeout_secs: u64,
    /// Maximum seconds with zero DOM progress (thoughts, status, text) before auto-stopping and retrying (0 disables).
    pub stall_timeout_secs: u64,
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
    /// Optional explicit CLI override for `auto_relay` (None preserves persisted accounts.json value).
    pub auto_relay_override: Option<bool>,
    /// Optional explicit CLI override for multi-account scheduling strategy.
    pub scheduling_strategy_override: Option<SchedulingStrategy>,
    /// Optional explicit CLI override for active quota patrol config.
    pub quota_patrol_override: Option<QuotaPatrolConfig>,
    /// Default cooldown seconds when Gemini Web doesn't state an exact reset time.
    pub default_quota_cooldown_secs: u64,
    /// Prefer Gemini Web Temporary Chat (临时对话) for new chats so history isn't cluttered.
    pub temporary_chat: bool,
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
            max_idle_tabs: MAX_MANAGED_TABS,
            min_interval_ms: 1000,
            request_timeout_secs: 180,
            stall_timeout_secs: 15,
            default_task_mode: false,
            default_permission_mode: PermissionMode::Bypass,
            default_thinking_level: None,
            txt_upload_threshold: 24_000,
            accounts_path: None,
            initial_authusers: Vec::new(),
            auto_relay: true,
            auto_relay_override: None,
            scheduling_strategy_override: None,
            quota_patrol_override: None,
            default_quota_cooldown_secs: 1800,
            temporary_chat: true,
        }
    }
}

/// Cooperative cancellation token propagated from SSE client disconnect into `WebPool`
/// so queued/generating turns abort promptly and click Stop on the active Gemini Web tab.
#[derive(Debug, Clone)]
pub struct TurnCancelToken {
    rx: watch::Receiver<bool>,
}

impl TurnCancelToken {
    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    pub async fn cancelled(&mut self) {
        if *self.rx.borrow() {
            return;
        }
        loop {
            if self.rx.changed().await.is_err() {
                return;
            }
            if *self.rx.borrow() {
                return;
            }
        }
    }
}

/// Sender half paired with [`TurnCancelToken`].
#[derive(Debug)]
pub struct TurnCancelHandle {
    tx: watch::Sender<bool>,
}

impl TurnCancelHandle {
    pub fn new() -> (Self, TurnCancelToken) {
        let (tx, rx) = watch::channel(false);
        (Self { tx }, TurnCancelToken { rx })
    }

    pub fn cancel(&self) {
        let _ = self.tx.send_replace(true);
    }
}

/// Optional streaming & cancellation channels attached to a single `WebPool` turn.
#[derive(Default)]
pub struct TurnStreamChannels {
    pub delta_tx: Option<mpsc::UnboundedSender<String>>,
    pub thought_tx: Option<mpsc::UnboundedSender<String>>,
    pub meta_tx: Option<mpsc::UnboundedSender<(String, Option<String>)>>,
    pub cancel: Option<TurnCancelToken>,
}

fn is_turn_cancelled(cancel: &Option<TurnCancelToken>) -> bool {
    cancel.as_ref().is_some_and(TurnCancelToken::is_cancelled)
}

async fn wait_turn_cancelled(cancel: &mut Option<TurnCancelToken>) {
    match cancel.as_mut() {
        Some(tok) => tok.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

struct AtomicCounterGuard<'a>(&'a AtomicUsize);

impl<'a> AtomicCounterGuard<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for AtomicCounterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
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
    /// When true, extract `<model-thoughts>` DOM text into streaming thought deltas and `TurnResponse.thoughts`.
    pub include_thoughts: bool,
    /// Full prompt (used on first turn of a session or if session must be recreated).
    pub full_prompt: String,
    /// Incremental prompt (used on subsequent turns of an already-pinned session).
    pub delta_prompt: Option<String>,
    /// Materialized attachments for cold-start / full prompt turns (auto-cleaned on Drop).
    pub full_attachments: AttachmentBatch,
    /// Materialized attachments for incremental turns (only current turn's attachments).
    pub delta_attachments: AttachmentBatch,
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
    pub thoughts: Option<String>,
    pub chat_url: String,
    pub model_used: String,
    pub effort_used: Option<String>,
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
    pub permission_event_seq: u64,
    pub default_thinking_level: Option<String>,
    pub active_account_id: String,
    pub active_account_display: String,
    pub account_count: usize,
    pub ready_accounts: usize,
    pub exhausted_accounts: usize,
    pub auto_relay: bool,
    pub relay_count: u64,
    pub scheduling_strategy: String,
    pub patrol_enabled: bool,
    pub patrol_interval_secs: u64,
    pub quota_alert_count: usize,
    pub temporary_chat: bool,
    pub stall_timeout_secs: u64,
    pub stall_recoveries: u64,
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
    slot_id: Option<usize>,
    task_mode_active: bool,
    last_used: Instant,
    turn_count: usize,
}

impl SessionBinding {
    fn new() -> Self {
        Self {
            account_id: None,
            chat_url: None,
            slot_id: None,
            task_mode_active: false,
            last_used: Instant::now(),
            turn_count: 0,
        }
    }
}

struct ManagedTabSlot {
    id: usize,
    tab: CdpTab,
    account_id: String,
    current_session: Option<String>,
    current_url: Option<String>,
    in_use: bool,
    is_blank: bool,
    task_mode_active: bool,
    last_used: Instant,
}

struct TabSlotCheckoutGuard {
    slot_id: usize,
    tab: CdpTab,
    tab_slots: Arc<Mutex<Vec<ManagedTabSlot>>>,
    submitted_prompt: Arc<AtomicBool>,
    detached_session: Arc<AtomicBool>,
    armed: bool,
}

impl TabSlotCheckoutGuard {
    fn new(
        slot_id: usize,
        tab: CdpTab,
        tab_slots: Arc<Mutex<Vec<ManagedTabSlot>>>,
        initially_detached: bool,
    ) -> Self {
        Self {
            slot_id,
            tab,
            tab_slots,
            submitted_prompt: Arc::new(AtomicBool::new(false)),
            detached_session: Arc::new(AtomicBool::new(initially_detached)),
            armed: true,
        }
    }

    fn mark_detached(&self) {
        self.detached_session.store(true, Ordering::SeqCst);
    }

    fn mark_submitted(&self) {
        self.detached_session.store(true, Ordering::SeqCst);
        self.submitted_prompt.store(true, Ordering::SeqCst);
    }

    fn was_submitted(&self) -> bool {
        self.submitted_prompt.load(Ordering::SeqCst)
    }

    fn was_detached(&self) -> bool {
        self.detached_session.load(Ordering::SeqCst)
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TabSlotCheckoutGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let slot_id = self.slot_id;
        let tab = self.tab.clone();
        let tab_slots = Arc::clone(&self.tab_slots);
        let submitted = self.submitted_prompt.load(Ordering::SeqCst);
        let detached = self.detached_session.load(Ordering::SeqCst);

        if !submitted {
            if let Ok(mut slots) = tab_slots.try_lock() {
                if let Some(s) = slots.iter_mut().find(|s| s.id == slot_id) {
                    s.in_use = false;
                    if detached {
                        s.current_session = None;
                        s.current_url = None;
                        s.is_blank = false;
                    }
                    s.last_used = Instant::now();
                }
                return;
            }
        }

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut should_close = false;
                if submitted {
                    // Tight fallback budget (<= 350ms) so even after a 1400ms hard abort
                    // total stop/close completes strictly within the 2000ms SLA.
                    let stopped =
                        stop_generation_for_cancel(&tab, Duration::from_millis(350)).await;
                    if !stopped {
                        should_close = true;
                    }
                }
                let removed_tab = {
                    let mut slots = tab_slots.lock().await;
                    if should_close {
                        slots
                            .iter()
                            .position(|s| s.id == slot_id)
                            .map(|pos| slots.remove(pos).tab)
                    } else {
                        if let Some(s) = slots.iter_mut().find(|s| s.id == slot_id) {
                            s.in_use = false;
                            if submitted || detached {
                                s.current_session = None;
                                s.current_url = None;
                                s.is_blank = false;
                            }
                            s.last_used = Instant::now();
                        }
                        None
                    }
                };
                if let Some(t) = removed_tab {
                    let _ = tokio::time::timeout(Duration::from_millis(150), t.close()).await;
                }
            });
        }
    }
}

struct CheckedOutSlot {
    slot_id: usize,
    tab: CdpTab,
    guard: TabSlotCheckoutGuard,
    is_new_chat: bool,
    used_reused_tab: bool,
    composer_verified: bool,
    prev_task_mode_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TabHealth {
    Healthy,
    Captcha(String),
    LoginRequired(String),
    Dead,
}

#[derive(Debug, Default, Clone)]
struct QuotaPatrolRuntime {
    runs_total: u64,
    last_run_ts: Option<u64>,
    next_run_ts: Option<u64>,
    last_outcome: Option<String>,
    last_checked_accounts: usize,
    last_reused_tabs: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuotaPatrolRunSummary {
    pub outcome: String,
    pub checked_accounts: usize,
    pub reused_tabs: usize,
    pub skipped_accounts: usize,
    pub reports: Vec<AccountQuotaReport>,
}

enum ProbeQuotaOutcome {
    Probed {
        report: AccountQuotaReport,
        reused_tab: bool,
    },
    SkippedNoIdleTab,
}

struct AtomicFlagResetGuard<'a>(&'a AtomicBool);

impl Drop for AtomicFlagResetGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 4-layer concurrency controller, multi-account relay scheduler & fixed-cap reusable CDP tab pool:
/// 1. Global concurrency semaphore (`max_concurrency <= 3`)
/// 2. Per-session strict serialization lock (`sessions`)
/// 3. Fixed-cap reusable tab slot pool (`max_tabs <= 3`) with in-page「新对话」SPA switching
/// 4. Startup & tab-open 1~3s random jitter + send pacing + background patrol & `/sorry/` circuit-breaker
pub struct WebPool {
    pub config: WebPoolConfig,
    browser: CdpBrowser,
    #[allow(dead_code)]
    app_url: String,
    accounts: Arc<AccountManager>,
    permissions: Arc<PermissionBroker>,
    default_thinking: RwLock<Option<String>>,
    temporary_chat: AtomicBool,
    max_concurrency_capped: usize,
    max_tabs: usize,
    semaphore: Arc<Semaphore>,
    sessions: Mutex<HashMap<String, Arc<Mutex<SessionBinding>>>>,
    tab_slots: Arc<Mutex<Vec<ManagedTabSlot>>>,
    next_slot_id: AtomicUsize,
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
    stall_recoveries: AtomicU64,
    quota_patrol_notify: Arc<Notify>,
    quota_patrol_running: AtomicBool,
    quota_patrol_state: std::sync::Mutex<QuotaPatrolRuntime>,
}

impl WebPool {
    #[cfg(test)]
    pub fn new_offline_for_test(config: WebPoolConfig) -> Arc<Self> {
        let accounts = Arc::new(AccountManager::load_or_init_with_overrides(
            config.accounts_path.clone(),
            &config.initial_authusers,
            config.app_url.as_deref(),
            config.auto_relay,
            config.auto_relay_override,
            config.scheduling_strategy_override,
            config.quota_patrol_override.clone(),
            config.default_quota_cooldown_secs,
        ));
        let app_url = accounts.active_target().app_url.clone();
        let max_conc = config.max_concurrency.clamp(1, MAX_MANAGED_TABS);
        let max_tabs = config.max_idle_tabs.clamp(max_conc, MAX_MANAGED_TABS);
        let initial_thinking = normalize_thinking_level(config.default_thinking_level.as_deref());
        let initial_temp_chat = config.temporary_chat;
        let permissions = Arc::new(PermissionBroker::new(config.default_permission_mode));
        let browser = CdpBrowser::new_offline(config.cdp_port);
        let pool = Arc::new(Self {
            config,
            browser,
            app_url,
            accounts,
            permissions,
            default_thinking: RwLock::new(initial_thinking),
            temporary_chat: AtomicBool::new(initial_temp_chat),
            max_concurrency_capped: max_conc,
            max_tabs,
            semaphore: Arc::new(Semaphore::new(max_conc)),
            sessions: Mutex::new(HashMap::new()),
            tab_slots: Arc::new(Mutex::new(Vec::new())),
            next_slot_id: AtomicUsize::new(1),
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
            stall_recoveries: AtomicU64::new(0),
            quota_patrol_notify: Arc::new(Notify::new()),
            quota_patrol_running: AtomicBool::new(false),
            quota_patrol_state: std::sync::Mutex::new(QuotaPatrolRuntime::default()),
        });
        let _ = pool.self_weak.set(Arc::downgrade(&pool));
        pool
    }

    pub async fn start(config: WebPoolConfig) -> Result<Arc<Self>, BridgeError> {
        let accounts = Arc::new(AccountManager::load_or_init_with_overrides(
            config.accounts_path.clone(),
            &config.initial_authusers,
            config.app_url.as_deref(),
            config.auto_relay,
            config.auto_relay_override,
            config.scheduling_strategy_override,
            config.quota_patrol_override.clone(),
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
        let max_conc = config.max_concurrency.clamp(1, MAX_MANAGED_TABS);
        let max_tabs = config.max_idle_tabs.clamp(max_conc, MAX_MANAGED_TABS);

        // Startup 1~3s random delay to avoid robotic burst patterns immediately after launch.
        let startup_delay_ms = random_jitter_ms(STARTUP_JITTER_MIN_MS, STARTUP_JITTER_MAX_MS);
        info!(
            "WebPool startup anti-bot jitter: waiting {startup_delay_ms}ms (max_concurrency={max_conc}, max_tabs={max_tabs})"
        );
        tokio::time::sleep(Duration::from_millis(startup_delay_ms)).await;

        let adopted_raw = adopt_existing_blank_tabs(
            &browser,
            &active_target.app_url,
            max_tabs,
            config.default_task_mode,
        )
        .await;
        let mut initial_slots = Vec::with_capacity(adopted_raw.len());
        let mut next_id = 1usize;
        for tab in adopted_raw {
            let id = next_id;
            next_id += 1;
            initial_slots.push(ManagedTabSlot {
                id,
                tab,
                account_id: active_target.id.clone(),
                current_session: None,
                current_url: Some(active_target.app_url.clone()),
                in_use: false,
                is_blank: true,
                task_mode_active: config.default_task_mode,
                last_used: Instant::now(),
            });
        }

        info!(
            "WebPool ready (cdp_port={}, headless={}, active_account={}, accounts={}, auto_relay={}, max_concurrency={}, max_tabs={}, adopted_tabs={})",
            config.cdp_port,
            browser.is_headless(),
            active_target.display_name,
            accounts.list_snapshots().len(),
            accounts.auto_relay_enabled(),
            max_conc,
            max_tabs,
            initial_slots.len(),
        );

        let initial_thinking = normalize_thinking_level(config.default_thinking_level.as_deref());
        let initial_temp_chat = config.temporary_chat;
        let permissions = Arc::new(PermissionBroker::new(config.default_permission_mode));
        let pool = Arc::new(Self {
            config,
            browser,
            app_url,
            accounts,
            permissions,
            default_thinking: RwLock::new(initial_thinking),
            temporary_chat: AtomicBool::new(initial_temp_chat),
            max_concurrency_capped: max_conc,
            max_tabs,
            semaphore: Arc::new(Semaphore::new(max_conc)),
            sessions: Mutex::new(HashMap::new()),
            tab_slots: Arc::new(Mutex::new(initial_slots)),
            next_slot_id: AtomicUsize::new(next_id),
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
            stall_recoveries: AtomicU64::new(0),
            quota_patrol_notify: Arc::new(Notify::new()),
            quota_patrol_running: AtomicBool::new(false),
            quota_patrol_state: std::sync::Mutex::new(QuotaPatrolRuntime::default()),
        });

        let _ = pool.self_weak.set(Arc::downgrade(&pool));
        pool.spawn_patrol_loop();
        pool.spawn_quota_patrol_loop();

        Ok(pool)
    }

    #[cfg(test)]
    pub(crate) fn dummy_for_test() -> Arc<Self> {
        let config = WebPoolConfig::default();
        let accounts = Arc::new(AccountManager::load_or_init(
            None,
            &[],
            None,
            false,
            config.default_quota_cooldown_secs,
        ));
        Arc::new(Self {
            config,
            browser: CdpBrowser::dummy_for_test(),
            app_url: "https://gemini.google.com/app".to_string(),
            accounts,
            permissions: Arc::new(PermissionBroker::new_in_memory(PermissionMode::Bypass)),
            default_thinking: RwLock::new(None),
            temporary_chat: AtomicBool::new(false),
            max_concurrency_capped: 1,
            max_tabs: 1,
            semaphore: Arc::new(Semaphore::new(1)),
            sessions: Mutex::new(HashMap::new()),
            tab_slots: Arc::new(Mutex::new(Vec::new())),
            next_slot_id: AtomicUsize::new(1),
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
            stall_recoveries: AtomicU64::new(0),
            quota_patrol_notify: Arc::new(Notify::new()),
            quota_patrol_running: AtomicBool::new(false),
            quota_patrol_state: std::sync::Mutex::new(QuotaPatrolRuntime::default()),
        })
    }

    pub fn accounts_manager(&self) -> &Arc<AccountManager> {
        &self.accounts
    }

    pub fn permission_broker(&self) -> &Arc<PermissionBroker> {
        &self.permissions
    }

    pub fn temporary_chat_enabled(&self) -> bool {
        self.temporary_chat.load(Ordering::Relaxed)
    }

    pub fn set_temporary_chat(&self, enabled: bool) -> bool {
        self.temporary_chat.store(enabled, Ordering::Relaxed);
        enabled
    }

    pub fn default_thinking_level(&self) -> Option<String> {
        self.default_thinking
            .read()
            .ok()
            .and_then(|g| g.clone())
    }

    pub fn set_default_thinking_level(&self, raw: Option<&str>) -> Result<Option<String>, String> {
        let trimmed = raw.map(str::trim).unwrap_or("");
        let next = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
            None
        } else {
            Some(
                normalize_thinking_level(Some(trimmed)).ok_or_else(|| {
                    format!(
                        "Unsupported thinking level '{}' (expected auto | low | medium | high)",
                        trimmed
                    )
                })?,
            )
        };
        if let Ok(mut guard) = self.default_thinking.write() {
            *guard = next.clone();
        }
        Ok(next)
    }

    /// Close all currently idle managed tabs (used on account switch or explicit cleanup).
    pub async fn drain_standby_tabs(&self) {
        let to_close: Vec<CdpTab> = {
            let mut slots = self.tab_slots.lock().await;
            let mut kept = Vec::with_capacity(slots.len());
            let mut closing = Vec::new();
            for slot in slots.drain(..) {
                if slot.in_use {
                    kept.push(slot);
                } else {
                    closing.push(slot.tab);
                }
            }
            *slots = kept;
            closing
        };
        for tab in to_close {
            tab.close().await;
        }
    }

    pub async fn switch_account(&self, account_id: &str) -> Result<AccountSnapshot, BridgeError> {
        let snap = self.accounts.switch_active(account_id)?;
        self.drain_standby_tabs().await;
        Ok(snap)
    }

    /// Low-frequency background quota patrol scheduler.
    /// Reuses idle warm tabs to avoid flashing windows and reacts immediately to runtime config updates.
    fn spawn_quota_patrol_loop(&self) {
        let Some(weak) = self.self_weak.get() else {
            return;
        };
        let weak = weak.clone();
        let notify = Arc::clone(&self.quota_patrol_notify);
        tokio::spawn(async move {
            loop {
                let Some(pool) = weak.upgrade() else {
                    break;
                };
                let cfg = pool.accounts.patrol_config();
                if !cfg.enabled {
                    if let Ok(mut rt) = pool.quota_patrol_state.lock() {
                        rt.next_run_ts = None;
                    }
                    drop(pool);
                    notify.notified().await;
                    continue;
                }
                let wait_secs = cfg.interval_secs.max(60);
                let next_ts = now_unix_ts().saturating_add(wait_secs);
                if let Ok(mut rt) = pool.quota_patrol_state.lock() {
                    rt.next_run_ts = Some(next_ts);
                }
                drop(pool);

                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(wait_secs)) => {
                        let Some(pool) = weak.upgrade() else {
                            break;
                        };
                        if pool.accounts.patrol_config().enabled {
                            let summary = pool.run_quota_patrol_once(false).await;
                            debug!(
                                "[QuotaPatrol] tick finished: outcome={}, checked={}, reused_tabs={}, skipped={}",
                                summary.outcome,
                                summary.checked_accounts,
                                summary.reused_tabs,
                                summary.skipped_accounts
                            );
                        }
                    }
                    _ = notify.notified() => {
                        continue;
                    }
                }
            }
        });
    }

    pub fn quota_patrol_status(&self) -> QuotaPatrolStatus {
        let cfg = self.accounts.patrol_config();
        let (active_alert_count, unacknowledged_alert_count) = self.accounts.alert_counts();
        let rt = self
            .quota_patrol_state
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        QuotaPatrolStatus {
            enabled: cfg.enabled,
            interval_secs: cfg.interval_secs,
            only_when_idle: cfg.only_when_idle,
            running: self.quota_patrol_running.load(Ordering::Acquire),
            runs_total: rt.runs_total,
            last_run_ts: rt.last_run_ts,
            next_run_ts: if cfg.enabled { rt.next_run_ts } else { None },
            last_outcome: rt.last_outcome,
            last_checked_accounts: rt.last_checked_accounts,
            last_reused_tabs: rt.last_reused_tabs,
            active_alert_count,
            unacknowledged_alert_count,
        }
    }

    pub fn update_quota_patrol_config(
        &self,
        enabled: Option<bool>,
        interval_secs: Option<u64>,
        only_when_idle: Option<bool>,
    ) -> Result<QuotaPatrolStatus, BridgeError> {
        let cfg = self
            .accounts
            .set_patrol_config(enabled, interval_secs, only_when_idle)?;
        {
            if let Ok(mut rt) = self.quota_patrol_state.lock() {
                rt.next_run_ts = if cfg.enabled {
                    Some(now_unix_ts().saturating_add(cfg.interval_secs))
                } else {
                    None
                };
            }
        }
        self.quota_patrol_notify.notify_one();
        Ok(self.quota_patrol_status())
    }

    /// Execute one low-frequency silent quota patrol round across enabled accounts.
    /// Reuses idle warm tabs to avoid flashing windows; skips when busy if `only_when_idle && !force`.
    pub async fn run_quota_patrol_once(&self, force: bool) -> QuotaPatrolRunSummary {
        if self
            .quota_patrol_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return QuotaPatrolRunSummary {
                outcome: "already_running".to_string(),
                checked_accounts: 0,
                reused_tabs: 0,
                skipped_accounts: 0,
                reports: Vec::new(),
            };
        }
        let _run_guard = AtomicFlagResetGuard(&self.quota_patrol_running);

        let cfg = self.accounts.patrol_config();
        let is_busy = || {
            self.active_slots.load(Ordering::Relaxed) > 0
                || self.queued_requests.load(Ordering::Relaxed) > 0
        };

        if !force && cfg.only_when_idle && is_busy() {
            let now_ts = now_unix_ts();
            if let Ok(mut rt) = self.quota_patrol_state.lock() {
                rt.last_run_ts = Some(now_ts);
                rt.last_outcome = Some("skipped_busy".to_string());
                rt.last_checked_accounts = 0;
                rt.last_reused_tabs = 0;
            }
            return QuotaPatrolRunSummary {
                outcome: "skipped_busy".to_string(),
                checked_accounts: 0,
                reused_tabs: 0,
                skipped_accounts: 0,
                reports: Vec::new(),
            };
        }

        let target_ids: Vec<String> = self
            .accounts
            .list_snapshots()
            .into_iter()
            .filter(|a| a.enabled)
            .map(|a| a.id)
            .collect();

        let mut reports = Vec::new();
        let mut checked_accounts = 0usize;
        let mut reused_tabs = 0usize;
        let mut skipped_accounts = 0usize;
        let mut errors = 0usize;

        for id in target_ids {
            if !force && cfg.only_when_idle && is_busy() {
                skipped_accounts += 1;
                break;
            }
            match self.probe_account_quota_inner(&id, true).await {
                Ok(ProbeQuotaOutcome::Probed { report, reused_tab }) => {
                    checked_accounts += 1;
                    if reused_tab {
                        reused_tabs += 1;
                    }
                    reports.push(report);
                }
                Ok(ProbeQuotaOutcome::SkippedNoIdleTab) => {
                    skipped_accounts += 1;
                }
                Err(e) => {
                    errors += 1;
                    warn!("[QuotaPatrol] probe failed for '{id}': {e}");
                    self.accounts.record_patrol_error_alert(&id, &e.to_string());
                }
            }
        }

        let outcome = if checked_accounts == 0 && errors == 0 && skipped_accounts > 0 {
            "skipped_no_idle_tab".to_string()
        } else if errors > 0 && checked_accounts > 0 {
            "partial_error".to_string()
        } else if errors > 0 {
            "error".to_string()
        } else {
            "ok".to_string()
        };

        let now_ts = now_unix_ts();
        if let Ok(mut rt) = self.quota_patrol_state.lock() {
            rt.runs_total = rt.runs_total.saturating_add(1);
            rt.last_run_ts = Some(now_ts);
            rt.last_outcome = Some(outcome.clone());
            rt.last_checked_accounts = checked_accounts;
            rt.last_reused_tabs = reused_tabs;
            if cfg.enabled {
                rt.next_run_ts = Some(now_ts.saturating_add(cfg.interval_secs));
            }
        }

        QuotaPatrolRunSummary {
            outcome,
            checked_accounts,
            reused_tabs,
            skipped_accounts,
            reports,
        }
    }

    /// Periodic background patrol: inspects browser targets and idle tab slots for `/sorry/`
    /// reCAPTCHA, signed-out sessions, crashed tabs, excess tabs (> 3), and stale session entries.
    fn spawn_patrol_loop(&self) {
        let Some(weak) = self.self_weak.get() else {
            return;
        };
        let weak = weak.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(PATROL_INTERVAL_SECS));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip immediate tick right at startup.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let Some(pool) = weak.upgrade() else {
                    break;
                };
                pool.run_patrol_tick().await;
            }
        });
    }

    async fn activate_captcha_cooldown(&self, reason: &str) {
        warn!(
            "Captcha/anti-bot triggered ({reason}); activating {CAPTCHA_COOLDOWN_SECS}s circuit-breaker cooldown"
        );
        let mut cd = self.cooldown_until.lock().await;
        let next = Instant::now() + Duration::from_secs(CAPTCHA_COOLDOWN_SECS);
        if cd.map(|cur| next > cur).unwrap_or(true) {
            *cd = Some(next);
        }
    }

    async fn run_patrol_tick(&self) {
        // 1. Check browser target list for any google.com/sorry page.
        if let Ok(targets) = self.browser.list_targets().await {
            if let Some(sorry) = targets
                .iter()
                .find(|t| t.target_type == "page" && is_sorry_url(&t.url))
            {
                self.activate_captcha_cooldown(&format!("patrol detected {}", sorry.url))
                    .await;
            }
        }

        // 2. Inspect idle managed tab slots (never touch in_use tabs).
        let idle_snapshots: Vec<(usize, String, CdpTab)> = {
            let slots = self.tab_slots.lock().await;
            slots
                .iter()
                .filter(|s| !s.in_use)
                .map(|s| (s.id, s.account_id.clone(), s.tab.clone()))
                .collect()
        };

        let mut dead_slot_ids: Vec<usize> = Vec::new();
        for (slot_id, account_id, tab) in idle_snapshots {
            match inspect_tab_health(&tab).await {
                TabHealth::Healthy => {}
                TabHealth::Captcha(detail) => {
                    self.activate_captcha_cooldown(&detail).await;
                }
                TabHealth::LoginRequired(reason) => {
                    if !account_id.is_empty() {
                        warn!("[Patrol] Idle tab slot #{slot_id} (account {account_id}) requires login: {reason}");
                        let _ = self.accounts.mark_login_required(&account_id, &reason);
                    }
                }
                TabHealth::Dead => {
                    debug!("[Patrol] Removing dead idle tab slot #{slot_id} ({})", tab.target_id);
                    dead_slot_ids.push(slot_id);
                }
            }
        }

        if !dead_slot_ids.is_empty() {
            let mut to_close = Vec::new();
            {
                let mut slots = self.tab_slots.lock().await;
                let mut kept = Vec::with_capacity(slots.len());
                for slot in slots.drain(..) {
                    if !slot.in_use && dead_slot_ids.contains(&slot.id) {
                        to_close.push(slot.tab);
                    } else {
                        kept.push(slot);
                    }
                }
                *slots = kept;
            }
            for tab in to_close {
                tab.close().await;
            }
        }

        // 3. Enforce max_tabs <= 3 cap and prune expired session bindings.
        self.evict_excess_idle_tabs().await;
        self.prune_stale_sessions().await;
    }

    /// Checkout a reusable tab slot (strictly capped at `max_tabs <= 3`).
    /// Prefers reusing an idle tab via in-page「新对话」SPA click instead of opening new tabs.
    async fn checkout_tab_slot(
        &self,
        account: &AccountTarget,
        session_key: Option<&str>,
        saved_chat_url: Option<&str>,
        deadline: Instant,
        cancel: &mut Option<TurnCancelToken>,
    ) -> Result<CheckedOutSlot, BridgeError> {
        enum PickAction {
            /// Exact same session already loaded in this idle tab (0ms hit).
            ReuseSameSession {
                slot_id: usize,
                tab: CdpTab,
                prev_task_mode: bool,
            },
            /// Idle blank tab for the same account (0ms hit for new chat).
            ReuseBlank {
                slot_id: usize,
                tab: CdpTab,
                prev_task_mode: bool,
            },
            /// Idle non-blank tab for the same account: click in-page「新对话」or navigate to `saved_chat_url`.
            ReuseIdleSameAccount {
                slot_id: usize,
                tab: CdpTab,
            },
            /// Idle tab currently on another account (when already at `max_tabs` cap): navigate in-place.
            ReuseIdleOtherAccount {
                slot_id: usize,
                tab: CdpTab,
            },
            /// Under `max_tabs <= 3` cap and no idle slot available: create a new tab after 1~3s jitter.
            CreateNewSlot,
        }

        let action = {
            let mut slots = self.tab_slots.lock().await;
            // Priority 1: Exact session match on the same account.
            let exact_idx = session_key.and_then(|key| {
                slots.iter().position(|s| {
                    !s.in_use
                        && s.account_id == account.id
                        && s.current_session.as_deref() == Some(key)
                })
            });

            if let Some(idx) = exact_idx {
                let s = &mut slots[idx];
                s.in_use = true;
                s.last_used = Instant::now();
                PickAction::ReuseSameSession {
                    slot_id: s.id,
                    tab: s.tab.clone(),
                    prev_task_mode: s.task_mode_active,
                }
            } else if saved_chat_url.is_none() {
                // Priority 2: Idle blank tab for the same account.
                if let Some(idx) = slots
                    .iter()
                    .position(|s| !s.in_use && s.account_id == account.id && s.is_blank)
                {
                    let s = &mut slots[idx];
                    s.in_use = true;
                    s.last_used = Instant::now();
                    PickAction::ReuseBlank {
                        slot_id: s.id,
                        tab: s.tab.clone(),
                        prev_task_mode: s.task_mode_active,
                    }
                } else if let Some(idx) = slots
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !s.in_use && s.account_id == account.id)
                    .min_by_key(|(_, s)| s.last_used)
                    .map(|(i, _)| i)
                {
                    // Priority 3: Reuse LRU idle tab of the same account by clicking in-page「新对话」!
                    let s = &mut slots[idx];
                    s.in_use = true;
                    s.current_session = None;
                    s.current_url = None;
                    s.is_blank = false;
                    s.last_used = Instant::now();
                    PickAction::ReuseIdleSameAccount {
                        slot_id: s.id,
                        tab: s.tab.clone(),
                    }
                } else if let Some(idx) = slots
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !s.in_use && s.account_id.is_empty())
                    .min_by_key(|(_, s)| s.last_used)
                    .map(|(i, _)| i)
                {
                    // Reclaim an unowned idle slot (e.g. cancelled mid cross-account navigation)
                    // and force full navigation to the requesting account's URL.
                    let s = &mut slots[idx];
                    s.in_use = true;
                    s.account_id.clear();
                    s.current_session = None;
                    s.current_url = None;
                    s.is_blank = false;
                    s.task_mode_active = false;
                    s.last_used = Instant::now();
                    PickAction::ReuseIdleOtherAccount {
                        slot_id: s.id,
                        tab: s.tab.clone(),
                    }
                } else if slots.len() < self.max_tabs {
                    // Priority 4: Still below max_tabs (<= 3), open a new reusable slot.
                    PickAction::CreateNewSlot
                } else if let Some(idx) = slots
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !s.in_use)
                    .min_by_key(|(_, s)| s.last_used)
                    .map(|(i, _)| i)
                {
                    // Priority 5: At max_tabs cap, reuse LRU idle tab from another account in-place.
                    // Clear account_id immediately so a cancel during navigation cannot leave
                    // stale ownership belonging to the previous account.
                    let s = &mut slots[idx];
                    s.in_use = true;
                    s.account_id.clear();
                    s.current_session = None;
                    s.current_url = None;
                    s.is_blank = false;
                    s.task_mode_active = false;
                    s.last_used = Instant::now();
                    PickAction::ReuseIdleOtherAccount {
                        slot_id: s.id,
                        tab: s.tab.clone(),
                    }
                } else {
                    PickAction::CreateNewSlot
                }
            } else {
                // Returning to a saved_chat_url whose tab was recycled: prefer an idle same-account tab.
                if let Some(idx) = slots
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !s.in_use && s.account_id == account.id)
                    .min_by_key(|(_, s)| s.last_used)
                    .map(|(i, _)| i)
                {
                    let s = &mut slots[idx];
                    s.in_use = true;
                    s.current_session = None;
                    s.current_url = None;
                    s.is_blank = false;
                    s.last_used = Instant::now();
                    PickAction::ReuseIdleSameAccount {
                        slot_id: s.id,
                        tab: s.tab.clone(),
                    }
                } else if let Some(idx) = slots
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !s.in_use && s.account_id.is_empty())
                    .min_by_key(|(_, s)| s.last_used)
                    .map(|(i, _)| i)
                {
                    let s = &mut slots[idx];
                    s.in_use = true;
                    s.account_id.clear();
                    s.current_session = None;
                    s.current_url = None;
                    s.is_blank = false;
                    s.task_mode_active = false;
                    s.last_used = Instant::now();
                    PickAction::ReuseIdleOtherAccount {
                        slot_id: s.id,
                        tab: s.tab.clone(),
                    }
                } else if slots.len() < self.max_tabs {
                    PickAction::CreateNewSlot
                } else if let Some(idx) = slots
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !s.in_use)
                    .min_by_key(|(_, s)| s.last_used)
                    .map(|(i, _)| i)
                {
                    let s = &mut slots[idx];
                    s.in_use = true;
                    s.account_id.clear();
                    s.current_session = None;
                    s.current_url = None;
                    s.is_blank = false;
                    s.task_mode_active = false;
                    s.last_used = Instant::now();
                    PickAction::ReuseIdleOtherAccount {
                        slot_id: s.id,
                        tab: s.tab.clone(),
                    }
                } else {
                    PickAction::CreateNewSlot
                }
            }
        };

        match action {
            PickAction::ReuseSameSession {
                slot_id,
                tab,
                prev_task_mode,
            } => {
                let mut guard = TabSlotCheckoutGuard::new(
                    slot_id,
                    tab.clone(),
                    Arc::clone(&self.tab_slots),
                    false,
                );
                if is_turn_cancelled(cancel) {
                    return Err(BridgeError::Cancelled(
                        "Client disconnected during tab checkout".into(),
                    ));
                }
                if composer_is_ready(&tab).await {
                    return Ok(CheckedOutSlot {
                        slot_id,
                        tab,
                        guard,
                        is_new_chat: false,
                        used_reused_tab: true,
                        composer_verified: true,
                        prev_task_mode_active: prev_task_mode,
                    });
                }
                if tab_is_alive(&tab).await {
                    return Ok(CheckedOutSlot {
                        slot_id,
                        tab,
                        guard,
                        is_new_chat: false,
                        used_reused_tab: true,
                        composer_verified: false,
                        prev_task_mode_active: prev_task_mode,
                    });
                }
                // Dead tab: remove slot and replace with a fresh tab.
                guard.disarm();
                self.remove_slot(slot_id).await;
                self.open_new_slot(account, saved_chat_url, deadline, cancel)
                    .await
            }
            PickAction::ReuseBlank {
                slot_id,
                tab,
                prev_task_mode,
            } => {
                let mut guard = TabSlotCheckoutGuard::new(
                    slot_id,
                    tab.clone(),
                    Arc::clone(&self.tab_slots),
                    false,
                );
                if is_turn_cancelled(cancel) {
                    return Err(BridgeError::Cancelled(
                        "Client disconnected during blank tab checkout".into(),
                    ));
                }
                if composer_is_ready(&tab).await {
                    return Ok(CheckedOutSlot {
                        slot_id,
                        tab,
                        guard,
                        is_new_chat: true,
                        used_reused_tab: true,
                        composer_verified: true,
                        prev_task_mode_active: prev_task_mode,
                    });
                }
                if tab_is_alive(&tab).await {
                    return Ok(CheckedOutSlot {
                        slot_id,
                        tab,
                        guard,
                        is_new_chat: true,
                        used_reused_tab: true,
                        composer_verified: false,
                        prev_task_mode_active: prev_task_mode,
                    });
                }
                guard.disarm();
                self.remove_slot(slot_id).await;
                self.open_new_slot(account, None, deadline, cancel).await
            }
            PickAction::ReuseIdleSameAccount { slot_id, tab } => {
                let mut guard = TabSlotCheckoutGuard::new(
                    slot_id,
                    tab.clone(),
                    Arc::clone(&self.tab_slots),
                    true,
                );
                if is_turn_cancelled(cancel) {
                    return Err(BridgeError::Cancelled(
                        "Client disconnected before reusing idle tab".into(),
                    ));
                }
                if !tab_is_alive(&tab).await {
                    guard.disarm();
                    self.remove_slot(slot_id).await;
                    return self
                        .open_new_slot(account, saved_chat_url, deadline, cancel)
                        .await;
                }
                if let Some(url) = saved_chat_url {
                    debug!("Reusing slot #{slot_id} in-place for saved chat {url}");
                    let nav_res = tokio::select! {
                        biased;
                        _ = wait_turn_cancelled(cancel) => {
                            return Err(BridgeError::Cancelled(
                                "Client disconnected during saved-chat tab navigation".into(),
                            ));
                        }
                        res = tab.navigate(url) => res,
                    };
                    if let Err(e) = nav_res {
                        guard.disarm();
                        self.release_slot_idle(slot_id).await;
                        return Err(e);
                    }
                    sleep_cancellable(Duration::from_millis(450), cancel).await?;
                    Ok(CheckedOutSlot {
                        slot_id,
                        tab,
                        guard,
                        is_new_chat: false,
                        used_reused_tab: true,
                        composer_verified: false,
                        prev_task_mode_active: false,
                    })
                } else {
                    // Click in-page「临时对话」or「新对话」SPA button instead of creating a new tab!
                    let prefer_temp = self.temporary_chat_enabled();
                    debug!("Reusing slot #{slot_id} via in-page New Chat button (temp_chat={prefer_temp})");
                    match click_new_chat_button(&tab, &account.app_url, prefer_temp, deadline, cancel)
                        .await
                    {
                        Ok(composer_ready) => Ok(CheckedOutSlot {
                            slot_id,
                            tab,
                            guard,
                            is_new_chat: true,
                            used_reused_tab: true,
                            composer_verified: composer_ready,
                            prev_task_mode_active: false,
                        }),
                        Err(e) => {
                            guard.disarm();
                            self.release_slot_idle(slot_id).await;
                            Err(e)
                        }
                    }
                }
            }
            PickAction::ReuseIdleOtherAccount { slot_id, tab } => {
                let mut guard = TabSlotCheckoutGuard::new(
                    slot_id,
                    tab.clone(),
                    Arc::clone(&self.tab_slots),
                    true,
                );
                if is_turn_cancelled(cancel) {
                    return Err(BridgeError::Cancelled(
                        "Client disconnected before cross-account tab reuse".into(),
                    ));
                }
                if !tab_is_alive(&tab).await {
                    guard.disarm();
                    self.remove_slot(slot_id).await;
                    return self
                        .open_new_slot(account, saved_chat_url, deadline, cancel)
                        .await;
                }
                let jitter_ms = random_jitter_ms(TAB_OPEN_JITTER_MIN_MS, TAB_OPEN_JITTER_MAX_MS);
                sleep_until_or_deadline_cancellable(
                    Duration::from_millis(jitter_ms),
                    deadline,
                    cancel,
                )
                .await?;
                let target_url = saved_chat_url.unwrap_or(&account.app_url);
                let nav_res = tokio::select! {
                    biased;
                    _ = wait_turn_cancelled(cancel) => {
                        return Err(BridgeError::Cancelled(
                            "Client disconnected during cross-account tab navigation".into(),
                        ));
                    }
                    res = tab.navigate(target_url) => res,
                };
                if let Err(e) = nav_res {
                    guard.disarm();
                    self.release_slot_idle(slot_id).await;
                    return Err(e);
                }
                sleep_cancellable(Duration::from_millis(450), cancel).await?;
                // Keep s.account_id empty until `wait_for_composer` confirms the target account
                // page is loaded; if cancelled before then, subsequent turns must re-navigate.
                Ok(CheckedOutSlot {
                    slot_id,
                    tab,
                    guard,
                    is_new_chat: saved_chat_url.is_none(),
                    used_reused_tab: true,
                    composer_verified: false,
                    prev_task_mode_active: false,
                })
            }
            PickAction::CreateNewSlot => {
                self.open_new_slot(account, saved_chat_url, deadline, cancel)
                    .await
            }
        }
    }

    async fn open_new_slot(
        &self,
        account: &AccountTarget,
        saved_chat_url: Option<&str>,
        deadline: Instant,
        cancel: &mut Option<TurnCancelToken>,
    ) -> Result<CheckedOutSlot, BridgeError> {
        // Stagger new tab creation with 1~3s random jitter to avoid anti-bot bursts.
        let jitter_ms = random_jitter_ms(TAB_OPEN_JITTER_MIN_MS, TAB_OPEN_JITTER_MAX_MS);
        debug!("Opening new managed tab slot after {jitter_ms}ms jitter");
        sleep_until_or_deadline_cancellable(Duration::from_millis(jitter_ms), deadline, cancel)
            .await?;

        let target_url = saved_chat_url.unwrap_or(&account.app_url);
        let tab = self.browser.create_tab(target_url).await?;
        let slot_id = self.next_slot_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut slots = self.tab_slots.lock().await;
            slots.push(ManagedTabSlot {
                id: slot_id,
                tab: tab.clone(),
                account_id: account.id.clone(),
                current_session: None,
                current_url: Some(target_url.to_string()),
                in_use: true,
                is_blank: saved_chat_url.is_none(),
                task_mode_active: false,
                last_used: Instant::now(),
            });
        }
        let guard = TabSlotCheckoutGuard::new(
            slot_id,
            tab.clone(),
            Arc::clone(&self.tab_slots),
            true,
        );
        Ok(CheckedOutSlot {
            slot_id,
            tab,
            guard,
            is_new_chat: saved_chat_url.is_none(),
            used_reused_tab: false,
            composer_verified: false,
            prev_task_mode_active: false,
        })
    }

    async fn release_slot_idle(&self, slot_id: usize) {
        let mut slots = self.tab_slots.lock().await;
        if let Some(s) = slots.iter_mut().find(|s| s.id == slot_id) {
            s.in_use = false;
            s.last_used = Instant::now();
        }
    }

    async fn remove_slot(&self, slot_id: usize) {
        let removed = {
            let mut slots = self.tab_slots.lock().await;
            if let Some(pos) = slots.iter().position(|s| s.id == slot_id) {
                Some(slots.remove(pos).tab)
            } else {
                None
            }
        };
        if let Some(tab) = removed {
            tab.close().await;
        }
    }

    async fn checkin_tab_slot(
        &self,
        slot_id: usize,
        tab: &CdpTab,
        account_id: &str,
        session_key: Option<&str>,
        exec_res: &Result<TurnResponse, BridgeError>,
        submitted_prompt: bool,
        detached_session: bool,
        stop_confirmed: bool,
    ) {
        match exec_res {
            Ok(resp) => {
                let mut slots = self.tab_slots.lock().await;
                if let Some(s) = slots.iter_mut().find(|s| s.id == slot_id) {
                    s.in_use = false;
                    s.account_id = account_id.to_string();
                    s.current_session = session_key.map(String::from);
                    s.current_url = Some(resp.chat_url.clone());
                    s.is_blank = false;
                    s.task_mode_active = resp.task_mode_active;
                    s.last_used = Instant::now();
                }
            }
            Err(BridgeError::Cancelled(_)) if submitted_prompt && !stop_confirmed => {
                warn!(
                    "Closing tab slot #{slot_id} ({}) on cancel because in-page Stop was not confirmed",
                    tab.target_id
                );
                self.remove_slot(slot_id).await;
            }
            Err(BridgeError::Blocked { reason, detail }) if reason == "CAPTCHA_REQUIRED" => {
                self.activate_captcha_cooldown(detail).await;
                let mut slots = self.tab_slots.lock().await;
                if let Some(s) = slots.iter_mut().find(|s| s.id == slot_id) {
                    s.in_use = false;
                    s.current_session = None;
                    s.current_url = None;
                    s.is_blank = false;
                    s.last_used = Instant::now();
                }
            }
            Err(_) => {
                let alive = tokio::time::timeout(Duration::from_millis(250), tab_is_alive(tab))
                    .await
                    .unwrap_or(false);
                if alive {
                    let mut slots = self.tab_slots.lock().await;
                    if let Some(s) = slots.iter_mut().find(|s| s.id == slot_id) {
                        s.in_use = false;
                        if submitted_prompt || detached_session {
                            s.current_session = None;
                            s.current_url = None;
                            s.is_blank = false;
                        }
                        s.last_used = Instant::now();
                    }
                } else {
                    self.remove_slot(slot_id).await;
                }
            }
        }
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
        let pinned_sessions = self.sessions.lock().await.len();
        let (idle_tabs, standby_tabs) = {
            let slots = self.tab_slots.lock().await;
            let total_warm = slots.len();
            let blank_idle = slots.iter().filter(|s| !s.in_use && s.is_blank).count();
            (total_warm, blank_idle)
        };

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
        let exhausted_accounts = snapshots
            .iter()
            .filter(|s| {
                s.enabled
                    && matches!(s.status, AccountStatus::Cooldown | AccountStatus::Exhausted)
            })
            .count();
        let patrol_cfg = self.accounts.patrol_config();
        let (_, unack_alerts) = self.accounts.alert_counts();

        let pending_permissions = self.permissions.pending_count().await;

        PoolStats {
            cdp_port: self.config.cdp_port,
            cdp_host_kind: host.kind.as_str().to_string(),
            cdp_host_label: host.label,
            cdp_host_browser: host.browser_version,
            cdp_host_pid: host.pid,
            headless: host.headless,
            max_concurrency: self.max_concurrency_capped,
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
            permission_event_seq: self.permissions.current_event_seq(),
            default_thinking_level: self.default_thinking_level(),
            active_account_id: active.id,
            active_account_display: active.display_name,
            account_count: snapshots.len(),
            ready_accounts,
            exhausted_accounts,
            auto_relay: self.accounts.auto_relay_enabled(),
            relay_count: self.accounts.relay_count(),
            scheduling_strategy: self.accounts.strategy().as_str().to_string(),
            patrol_enabled: patrol_cfg.enabled,
            patrol_interval_secs: patrol_cfg.interval_secs,
            quota_alert_count: unack_alerts,
            temporary_chat: self.temporary_chat_enabled(),
            stall_timeout_secs: self.config.stall_timeout_secs,
            stall_recoveries: self.stall_recoveries.load(Ordering::Relaxed),
        }
    }

    /// Execute one prompt turn synchronously with full 4-layer concurrency control.
    pub async fn execute_turn(&self, req: TurnRequest) -> Result<TurnResponse, BridgeError> {
        self.execute_turn_with_channels(req, TurnStreamChannels::default())
            .await
    }

    /// Execute one prompt turn, optionally streaming live DOM text deltas over `delta_tx`.
    pub async fn execute_turn_with_stream(
        &self,
        req: TurnRequest,
        delta_tx: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<TurnResponse, BridgeError> {
        self.execute_turn_with_channels(
            req,
            TurnStreamChannels {
                delta_tx,
                ..TurnStreamChannels::default()
            },
        )
        .await
    }

    /// Execute one prompt turn, emitting resolved `(served_model, served_effort)` over `meta_tx`
    /// right after submission (before text deltas) and live DOM text deltas over `delta_tx`.
    #[allow(dead_code)]
    pub async fn execute_turn_with_stream_and_meta(
        &self,
        req: TurnRequest,
        delta_tx: Option<mpsc::UnboundedSender<String>>,
        meta_tx: Option<mpsc::UnboundedSender<(String, Option<String>)>>,
    ) -> Result<TurnResponse, BridgeError> {
        self.execute_turn_with_channels(
            req,
            TurnStreamChannels {
                delta_tx,
                meta_tx,
                ..TurnStreamChannels::default()
            },
        )
        .await
    }

    /// Execute one prompt turn with full streaming channels (`delta_tx`, optional `thought_tx`,
    /// `meta_tx`) and cooperative client-disconnect cancellation (`cancel`).
    pub async fn execute_turn_with_channels(
        &self,
        req: TurnRequest,
        mut channels: TurnStreamChannels,
    ) -> Result<TurnResponse, BridgeError> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(self.config.request_timeout_secs.max(10));
        self.total_requests.fetch_add(1, Ordering::Relaxed);

        if is_turn_cancelled(&channels.cancel) {
            return Err(BridgeError::Cancelled(
                "Client disconnected before turn started".into(),
            ));
        }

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
                let guard = tokio::select! {
                    biased;
                    _ = wait_turn_cancelled(&mut channels.cancel) => {
                        return Err(BridgeError::Cancelled(
                            "Client disconnected while waiting for per-session lock".into(),
                        ));
                    }
                    lock_res = tokio::time::timeout(remaining, m.lock()) => {
                        lock_res.map_err(|_| {
                            BridgeError::Timeout(
                                "Timed out waiting for per-session serialization lock".into(),
                            )
                        })?
                    }
                };
                Some(guard)
            }
            None => None,
        };

        // Layer 1: Acquire global concurrency slot from Semaphore.
        let _permit = {
            let _queued_guard = AtomicCounterGuard::new(&self.queued_requests);
            let remaining = deadline.saturating_duration_since(Instant::now());
            tokio::select! {
                biased;
                _ = wait_turn_cancelled(&mut channels.cancel) => {
                    return Err(BridgeError::Cancelled(
                        "Client disconnected while waiting in concurrency queue".into(),
                    ));
                }
                permit_res = tokio::time::timeout(remaining, self.semaphore.clone().acquire_owned()) => {
                    match permit_res {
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
                    }
                }
            }
        };

        let result = {
            let _active_guard = AtomicCounterGuard::new(&self.active_slots);
            self.run_in_slot(
                &req,
                session_guard.as_deref_mut(),
                deadline,
                started,
                channels,
            )
            .await
        };

        match &result {
            Ok(_) => {
                self.consecutive_errors.store(0, Ordering::Relaxed);
            }
            Err(BridgeError::Cancelled(_)) => {
                // Client-initiated cancellation must not penalize server health or trigger cooldown.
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

    #[allow(clippy::too_many_arguments)]
    async fn run_in_slot(
        &self,
        req: &TurnRequest,
        mut binding: Option<&mut SessionBinding>,
        deadline: Instant,
        started: Instant,
        mut channels: TurnStreamChannels,
    ) -> Result<TurnResponse, BridgeError> {
        // Layer 4a: Honor adaptive error cooldown before dispatching.
        self.wait_for_cooldown(deadline, &mut channels.cancel).await?;

        let mut tried_accounts: Vec<String> = Vec::new();
        let mut tries: usize = 0;
        let mut relayed_from: Option<String> = None;

        loop {
            if is_turn_cancelled(&channels.cancel) {
                return Err(BridgeError::Cancelled(
                    "Client disconnected before account dispatch".into(),
                ));
            }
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

            let _in_flight_guard = self.accounts.begin_in_flight(&account.id);
            let mut emitted_any = false;
            let mut send_state = SendState::Preparing;
            let attempt_res = self
                .run_single_attempt(
                    req,
                    &account,
                    binding.as_deref_mut(),
                    deadline,
                    started,
                    channels.delta_tx.as_ref(),
                    channels.thought_tx.as_ref(),
                    channels.meta_tx.as_ref(),
                    &mut channels.cancel,
                    &mut emitted_any,
                    &mut send_state,
                )
                .await;
            drop(_in_flight_guard);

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
                Err(BridgeError::Cancelled(reason)) => {
                    return Err(BridgeError::Cancelled(reason));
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
                    let quota_err = BridgeError::QuotaExhausted {
                        account_id: account.id.clone(),
                        model,
                        reason,
                        reset_hint,
                        cooldown_secs,
                    };
                    if send_state.allows_account_relay(&quota_err, emitted_any) && next.is_some() {
                        if relayed_from.is_none() {
                            relayed_from = Some(account.display_name.clone());
                        }
                        self.drain_standby_tabs().await;
                        warn!(
                            "Account '{}' hit quota limit before streaming started (SendState={:?}); automatically relaying to next account",
                            account.display_name, send_state
                        );
                        continue;
                    }
                    if next.is_some() && !send_state.allows_account_relay(&quota_err, emitted_any) {
                        warn!(
                            "Account '{}' hit quota error while SendState={:?} (emitted_any={}); suppressing automatic account relay",
                            account.display_name, send_state, emitted_any
                        );
                    }
                    return Err(quota_err);
                }
                Err(BridgeError::LoginRequired(reason)) => {
                    self.accounts.record_usage(&account.id, false, 0, 0);
                    let next = self.accounts.mark_login_required(&account.id, &reason);
                    let login_err = BridgeError::LoginRequired(reason);
                    if send_state.allows_account_relay(&login_err, emitted_any) && next.is_some() {
                        if relayed_from.is_none() {
                            relayed_from = Some(account.display_name.clone());
                        }
                        self.drain_standby_tabs().await;
                        warn!(
                            "Account '{}' requires login before send (SendState={:?}); automatically relaying to next account",
                            account.display_name, send_state
                        );
                        continue;
                    }
                    if next.is_some() && !send_state.allows_account_relay(&login_err, emitted_any) {
                        warn!(
                            "Account '{}' reported LoginRequired while SendState={:?} (emitted_any={}); suppressing automatic account relay",
                            account.display_name, send_state, emitted_any
                        );
                    }
                    return Err(login_err);
                }
                Err(other) => {
                    self.accounts.record_usage(&account.id, false, 0, 0);
                    if send_state.is_maybe_sent() {
                        warn!(
                            "Account '{}' failed in ambiguous SendState={:?}; blind resend and account relay suppressed",
                            account.display_name, send_state
                        );
                    } else if send_state.is_pre_send_failed() {
                        debug!(
                            "Account '{}' failed pre-send ({:?}): {}",
                            account.display_name, send_state, other
                        );
                    }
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
        thought_tx: Option<&mpsc::UnboundedSender<String>>,
        meta_tx: Option<&mpsc::UnboundedSender<(String, Option<String>)>>,
        cancel: &mut Option<TurnCancelToken>,
        emitted_any: &mut bool,
        send_state: &mut SendState,
    ) -> Result<TurnResponse, BridgeError> {
        *send_state = SendState::Preparing;
        // Layer 3: Checkout a reusable tab slot (max 3 tabs total), preferring in-page「新对话」SPA click.
        let task_mode = req.task_mode.unwrap_or(self.config.default_task_mode);
        let saved_chat_url: Option<String> = if let Some(b) = binding.as_deref_mut() {
            // If this session was previously pinned to a different account (e.g. A -> B relay),
            // detach the old chat URL so Account B starts cleanly with `req.full_prompt`.
            if b.account_id.as_deref() != Some(account.id.as_str()) {
                b.chat_url = None;
                b.slot_id = None;
                b.task_mode_active = false;
                b.account_id = Some(account.id.clone());
            }
            b.chat_url.clone()
        } else {
            None
        };

        let checked = self
            .checkout_tab_slot(
                account,
                req.session_key.as_deref(),
                saved_chat_url.as_deref(),
                deadline,
                cancel,
            )
            .await?;
        let slot_id = checked.slot_id;
        let tab = checked.tab;
        let mut slot_guard = checked.guard;
        let is_new_chat = checked.is_new_chat;
        let used_standby_tab = checked.used_reused_tab;
        let composer_verified = checked.composer_verified;
        let prev_task_mode_active = binding
            .as_deref()
            .map(|b| b.task_mode_active)
            .unwrap_or(checked.prev_task_mode_active);
        let host = self.browser.host_info();
        let mut stop_confirmed = false;

        let exec_res = async {
            if is_turn_cancelled(cancel) {
                return Err(BridgeError::Cancelled(
                    "Client disconnected before page preparation".into(),
                ));
            }
            if !composer_verified {
                tokio::select! {
                    biased;
                    _ = wait_turn_cancelled(cancel) => {
                        return Err(BridgeError::Cancelled(
                            "Client disconnected while waiting for composer".into(),
                        ));
                    }
                    res = wait_for_composer(&tab, deadline) => {
                        res?;
                    }
                }
                // Confirm target account ownership only after navigation + composer readiness.
                {
                    let mut slots = self.tab_slots.lock().await;
                    if let Some(s) = slots.iter_mut().find(|s| s.id == slot_id) {
                        if s.account_id.is_empty() {
                            s.account_id = account.id.clone();
                            s.current_url = saved_chat_url
                                .clone()
                                .or_else(|| Some(account.app_url.clone()));
                            s.is_blank = is_new_chat;
                        }
                    }
                }
            }

            if is_new_chat && self.temporary_chat_enabled() {
                slot_guard.mark_detached();
                let _ = ensure_temporary_chat(&tab, deadline, cancel).await?;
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

            let default_thinking = self.default_thinking_level();
            let effective_thinking = normalize_thinking_level(req.thinking_level.as_deref())
                .or(default_thinking);
            let native_thinking =
                thinking_native_level_for_mode(task_mode_active, effective_thinking.as_deref());
            let _ = select_model_and_thinking(&tab, &req.model, native_thinking).await;
            let _ = apply_thinking_protocol_override(
                &tab,
                effective_thinking.as_deref(),
                thinking_protocol_write_allowed(task_mode_active),
            )
            .await;
            let pre_served_model = detect_active_web_model(&tab, &req.model).await;

            let (prompt_to_send, attachments_to_send, used_incremental) = if !is_new_chat {
                let has_delta_text = req
                    .delta_prompt
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                let has_delta_att = !req.delta_attachments.is_empty();
                if has_delta_text || has_delta_att {
                    (
                        req.delta_prompt.as_deref().unwrap_or(""),
                        &req.delta_attachments,
                        true,
                    )
                } else {
                    (req.full_prompt.as_str(), &req.full_attachments, false)
                }
            } else {
                (req.full_prompt.as_str(), &req.full_attachments, false)
            };
            let attachment_paths = attachments_to_send.paths();

            let prev_reply_count = count_model_responses(&tab).await.unwrap_or(0);

            // Layer 4b: Pacing stagger so concurrent tabs don't hit Send on the exact same millisecond.
            self.wait_for_pacing(deadline, cancel).await?;

            if is_turn_cancelled(cancel) {
                return Err(BridgeError::Cancelled(
                    "Client disconnected before prompt submission".into(),
                ));
            }

            let effective_perm_mode = req
                .permission_mode
                .unwrap_or_else(|| self.permissions.current_mode());

            let effective_stall_secs = effective_stall_timeout_secs(
                self.config.stall_timeout_secs,
                &pre_served_model,
                effective_thinking.as_deref(),
            );

            let sub_outcome = {
                tokio::select! {
                    biased;
                    _ = wait_turn_cancelled(cancel) => None,
                    sub_res = submit_prompt(
                        &tab,
                        prompt_to_send,
                        &attachment_paths,
                        self.config.txt_upload_threshold,
                        send_state,
                        Some(&slot_guard),
                    ) => {
                        Some(sub_res)
                    }
                }
            };
            match sub_outcome {
                None => {
                    // Client disconnected while `submit_prompt` was in-flight (file upload,
                    // text insertion, or dispatch confirmation). Mark submitted so checkin/drop
                    // enforces the <=2s Stop-or-close SLA and never leaves dirty composer state.
                    slot_guard.mark_submitted();
                    info!(
                        "SSE client disconnected during prompt submission; stopping tab {}",
                        tab.target_id
                    );
                    stop_confirmed =
                        stop_generation_for_cancel(&tab, Duration::from_millis(950)).await;
                    return Err(BridgeError::Cancelled(
                        "Client disconnected during prompt submission".into(),
                    ));
                }
                Some(sub_res) => {
                    sub_res?;
                }
            }
            if is_turn_cancelled(cancel) {
                info!(
                    "SSE client disconnected right after prompt submission; stopping tab {}",
                    tab.target_id
                );
                stop_confirmed =
                    stop_generation_for_cancel(&tab, Duration::from_millis(950)).await;
                return Err(BridgeError::Cancelled(
                    "Client disconnected right after prompt submission".into(),
                ));
            }
            let pre_served_effort = tokio::select! {
                biased;
                _ = wait_turn_cancelled(cancel) => {
                    info!(
                        "SSE client disconnected while resolving wire effort; stopping tab {}",
                        tab.target_id
                    );
                    stop_confirmed =
                        stop_generation_for_cancel(&tab, Duration::from_millis(950)).await;
                    return Err(BridgeError::Cancelled(
                        "Client disconnected after prompt submission".into(),
                    ));
                }
                eff = resolve_wire_thinking_level(
                    &tab,
                    effective_thinking.as_deref(),
                    task_mode_active,
                    &pre_served_model,
                ) => eff,
            };
            if let Some(mtx) = meta_tx {
                let _ = mtx.send((pre_served_model.clone(), pre_served_effort.clone()));
            }
            let first_outcome = wait_for_reply_stream(
                &tab,
                prev_reply_count,
                started,
                deadline,
                delta_tx,
                thought_tx,
                req.include_thoughts,
                cancel,
                &mut stop_confirmed,
                emitted_any,
                &account.id,
                &req.model,
                &self.permissions,
                effective_perm_mode,
                req.session_key.as_deref(),
                effective_stall_secs,
                effective_stall_secs > 0,
                None,
            )
            .await?;

            let (content, thoughts, ttft_ms, permissions_handled) = match first_outcome {
                WaitStreamOutcome::Completed {
                    content,
                    thoughts,
                    ttft_ms,
                    audits,
                    ..
                } => (content, thoughts, ttft_ms, audits),
                WaitStreamOutcome::GenericError {
                    text,
                    mut audits,
                } => {
                    warn!(
                        "Gemini Web returned generic fallback error ({} chars) on tab {}; clean-retrying once in-tab without streaming error text...",
                        text.chars().count(),
                        tab.target_id
                    );
                    stop_generation(&tab).await;
                    if is_turn_cancelled(cancel) {
                        return Err(BridgeError::Cancelled(
                            "Client disconnected during generic-error recovery".into(),
                        ));
                    }
                    if *emitted_any {
                        return Err(BridgeError::CaptureFailed(format!(
                            "Gemini Web returned generic error after partial stream output: {}",
                            preview_fallback_error(&text)
                        )));
                    }
                    if Instant::now() + Duration::from_secs(3) >= deadline {
                        return Err(BridgeError::CaptureFailed(format!(
                            "Gemini Web returned generic error: {}",
                            preview_fallback_error(&text)
                        )));
                    }
                    let full_attachment_paths = req.full_attachments.paths();
                    let retry_prev_count = reset_clean_chat_and_submit_prompt(
                        &tab,
                        &account.app_url,
                        host.kind.is_gemini_desktop(),
                        self.temporary_chat_enabled(),
                        task_mode_active,
                        &req.model,
                        effective_thinking.as_deref(),
                        req.full_prompt.as_str(),
                        &full_attachment_paths,
                        self.config.txt_upload_threshold,
                        deadline,
                        cancel,
                        send_state,
                        Some(&slot_guard),
                    )
                    .await?;
                    info!(
                        "Generic-error self-heal: reset clean chat in-tab and re-submitted prompt on tab {}",
                        tab.target_id
                    );
                    match wait_for_reply_stream(
                        &tab,
                        retry_prev_count,
                        started,
                        deadline,
                        delta_tx,
                        thought_tx,
                        req.include_thoughts,
                        cancel,
                        &mut stop_confirmed,
                        emitted_any,
                        &account.id,
                        &req.model,
                        &self.permissions,
                        effective_perm_mode,
                        req.session_key.as_deref(),
                        effective_stall_secs,
                        false,
                        None,
                    )
                    .await?
                    {
                        WaitStreamOutcome::Completed {
                            content,
                            thoughts,
                            ttft_ms,
                            audits: retry_audits,
                            ..
                        } => {
                            audits.extend(retry_audits);
                            (content, thoughts, ttft_ms, audits)
                        }
                        WaitStreamOutcome::GenericError {
                            text: retry_text,
                            ..
                        } => {
                            stop_generation(&tab).await;
                            return Err(BridgeError::CaptureFailed(format!(
                                "Gemini Web returned generic error again after clean retry: {}",
                                preview_fallback_error(&retry_text)
                            )));
                        }
                        _ => {
                            stop_generation(&tab).await;
                            return Err(BridgeError::CaptureFailed(
                                "Gemini Web clean retry after generic error did not complete"
                                    .into(),
                            ));
                        }
                    }
                }
                WaitStreamOutcome::StalledPreOutput {
                    elapsed_secs,
                    mut audits,
                } => {
                    self.stall_recoveries.fetch_add(1, Ordering::Relaxed);
                    warn!(
                        "Gemini Web stalled for {}s with zero DOM progress before first token on tab {}; auto-clicking Stop and retrying in-tab...",
                        elapsed_secs,
                        tab.target_id
                    );
                    stop_generation(&tab).await;
                    if is_turn_cancelled(cancel) {
                        return Err(BridgeError::Cancelled(
                            "Client disconnected during pre-output stall recovery".into(),
                        ));
                    }
                    if Instant::now() + Duration::from_secs(3) >= deadline {
                        return Err(BridgeError::Timeout(format!(
                            "Gemini Web response stalled with no DOM progress for {elapsed_secs}s before deadline"
                        )));
                    }

                    let retry_prev_count = if let Some(regen_base) =
                        try_click_regenerate_button(&tab).await
                    {
                        info!(
                            "Stall self-heal: clicked in-page Regenerate button on tab {} (base_count={regen_base})",
                            tab.target_id
                        );
                        regen_base
                    } else if is_new_chat {
                        let fresh_count = reset_clean_chat_and_submit_prompt(
                            &tab,
                            &account.app_url,
                            host.kind.is_gemini_desktop(),
                            self.temporary_chat_enabled(),
                            task_mode_active,
                            &req.model,
                            effective_thinking.as_deref(),
                            prompt_to_send,
                            &attachment_paths,
                            self.config.txt_upload_threshold,
                            deadline,
                            cancel,
                            send_state,
                            Some(&slot_guard),
                        )
                        .await?;
                        info!(
                            "Stall self-heal: reset clean chat in-tab and re-submitted prompt on tab {}",
                            tab.target_id
                        );
                        fresh_count
                    } else {
                        wait_for_composer(&tab, deadline).await?;
                        let cur_count = count_model_responses(&tab).await.unwrap_or(prev_reply_count);
                        submit_prompt(
                            &tab,
                            prompt_to_send,
                            &attachment_paths,
                            self.config.txt_upload_threshold,
                            send_state,
                            Some(&slot_guard),
                        )
                        .await?;
                        info!(
                            "Stall self-heal: re-submitted prompt in multi-turn session on tab {}",
                            tab.target_id
                        );
                        cur_count
                    };

                    match wait_for_reply_stream(
                        &tab,
                        retry_prev_count,
                        started,
                        deadline,
                        delta_tx,
                        thought_tx,
                        req.include_thoughts,
                        cancel,
                        &mut stop_confirmed,
                        emitted_any,
                        &account.id,
                        &req.model,
                        &self.permissions,
                        effective_perm_mode,
                        req.session_key.as_deref(),
                        effective_stall_secs,
                        false,
                        None,
                    )
                    .await?
                    {
                        WaitStreamOutcome::Completed {
                            content,
                            thoughts,
                            ttft_ms,
                            audits: retry_audits,
                            ..
                        } => {
                            audits.extend(retry_audits);
                            (content, thoughts, ttft_ms, audits)
                        }
                        WaitStreamOutcome::GenericError { text, .. } => {
                            stop_generation(&tab).await;
                            return Err(BridgeError::CaptureFailed(format!(
                                "Gemini Web returned generic error after stall retry: {}",
                                preview_fallback_error(&text)
                            )));
                        }
                        _ => {
                            stop_generation(&tab).await;
                            return Err(BridgeError::Timeout(
                                "Gemini Web response stalled again after auto-stop retry".into(),
                            ));
                        }
                    }
                }
                WaitStreamOutcome::StalledMidStream {
                    partial_text,
                    partial_thoughts,
                    ttft_ms: first_ttft,
                    elapsed_secs,
                    mut audits,
                } => {
                    self.stall_recoveries.fetch_add(1, Ordering::Relaxed);
                    warn!(
                        "Gemini Web stalled mid-stream ({} chars emitted) for {}s on tab {}; auto-clicking Stop + Continue...",
                        partial_text.len(),
                        elapsed_secs,
                        tab.target_id
                    );
                    stop_generation(&tab).await;
                    if is_turn_cancelled(cancel) {
                        return Err(BridgeError::Cancelled(
                            "Client disconnected during mid-stream stall recovery".into(),
                        ));
                    }
                    if Instant::now() + Duration::from_secs(3) >= deadline {
                        return Err(BridgeError::Timeout(format!(
                            "Gemini Web response stalled mid-stream for {elapsed_secs}s before deadline"
                        )));
                    }

                    let post_stop_count =
                        count_model_responses(&tab).await.unwrap_or(prev_reply_count);
                    let clicked_continue = try_click_continue_button(&tab).await;
                    if clicked_continue {
                        info!(
                            "Stall self-heal: clicked in-page Continue button on tab {}",
                            tab.target_id
                        );
                    } else {
                        wait_for_composer(&tab, deadline).await?;
                        submit_prompt(
                            &tab,
                            "请紧接着刚才中断的位置继续输出剩余内容，不要重复已输出的部分。",
                            &[],
                            self.config.txt_upload_threshold,
                            send_state,
                            Some(&slot_guard),
                        )
                        .await?;
                        info!(
                            "Stall self-heal: submitted continuation prompt on tab {}",
                            tab.target_id
                        );
                    }

                    let in_place_prefix = clicked_continue.then_some(partial_text.as_str());
                    match wait_for_reply_stream(
                        &tab,
                        post_stop_count,
                        started,
                        deadline,
                        delta_tx,
                        thought_tx,
                        req.include_thoughts,
                        cancel,
                        &mut stop_confirmed,
                        emitted_any,
                        &account.id,
                        &req.model,
                        &self.permissions,
                        effective_perm_mode,
                        req.session_key.as_deref(),
                        effective_stall_secs,
                        false,
                        in_place_prefix,
                    )
                    .await?
                    {
                        WaitStreamOutcome::Completed {
                            content: cont_text,
                            thoughts: cont_thoughts,
                            ttft_ms: cont_ttft,
                            audits: retry_audits,
                            resumed_in_place,
                        } => {
                            audits.extend(retry_audits);
                            let merged = if resumed_in_place {
                                cont_text
                            } else {
                                format!("{partial_text}{cont_text}")
                            };
                            let merged_thoughts = match (partial_thoughts, cont_thoughts) {
                                (Some(a), Some(b)) if resumed_in_place => {
                                    if b.len() >= a.len() { Some(b) } else { Some(a) }
                                }
                                (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
                                (Some(a), None) => Some(a),
                                (None, Some(b)) => Some(b),
                                (None, None) => None,
                            };
                            (merged, merged_thoughts, first_ttft.or(cont_ttft), audits)
                        }
                        WaitStreamOutcome::GenericError { text, .. } => {
                            stop_generation(&tab).await;
                            return Err(BridgeError::CaptureFailed(format!(
                                "Gemini Web returned generic error after mid-stream continuation: {}",
                                preview_fallback_error(&text)
                            )));
                        }
                        _ => {
                            stop_generation(&tab).await;
                            return Err(BridgeError::Timeout(
                                "Gemini Web mid-stream continuation stalled again after auto-stop"
                                    .into(),
                            ));
                        }
                    }
                }
            };
            let chat_url = get_current_url(&tab)
                .await
                .unwrap_or_else(|_| account.app_url.clone());

            let final_served_model = detect_active_web_model(&tab, &pre_served_model).await;
            let final_served_effort = resolve_wire_thinking_level(
                &tab,
                effective_thinking.as_deref(),
                task_mode_active,
                &final_served_model,
            )
            .await
            .or(pre_served_effort);

            let input_tokens = estimate_tokens(prompt_to_send);
            let output_tokens = estimate_tokens(&content);

            Ok(TurnResponse {
                content,
                thoughts,
                chat_url,
                model_used: final_served_model,
                effort_used: final_served_effort,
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

        let submitted_prompt = slot_guard.was_submitted() || send_state.may_have_reached_server();
        let detached_session = slot_guard.was_detached();
        slot_guard.disarm();
        self.checkin_tab_slot(
            slot_id,
            &tab,
            &account.id,
            req.session_key.as_deref(),
            &exec_res,
            submitted_prompt,
            detached_session,
            stop_confirmed,
        )
        .await;

        if let Some(b) = binding {
            b.last_used = Instant::now();
            match &exec_res {
                Ok(resp) => {
                    if resp.chat_url.contains("/app/") {
                        b.chat_url = Some(resp.chat_url.clone());
                    }
                    b.account_id = Some(account.id.clone());
                    b.slot_id = Some(slot_id);
                    b.task_mode_active = resp.task_mode_active;
                    b.turn_count += 1;
                }
                Err(_) => {
                    b.slot_id = None;
                }
            }
        }

        exec_res
    }

    /// Actively probe a specific account's signed-in identity, subscription tier, active limit banners,
    /// and model picker availability directly from Gemini Web DOM without flashing a popup window/tab.
    pub async fn probe_account_quota(
        &self,
        account_id: &str,
    ) -> Result<AccountQuotaReport, BridgeError> {
        match self.probe_account_quota_inner(account_id, false).await? {
            ProbeQuotaOutcome::Probed { report, .. } => Ok(report),
            ProbeQuotaOutcome::SkippedNoIdleTab => Err(BridgeError::Other(anyhow::anyhow!(
                "当前无可用空闲热标签页，已跳过静默巡检"
            ))),
        }
    }

    async fn probe_account_quota_inner(
        &self,
        account_id: &str,
        silent_idle_only: bool,
    ) -> Result<ProbeQuotaOutcome, BridgeError> {
        let target = self
            .accounts
            .get_target(account_id)
            .ok_or_else(|| BridgeError::Other(anyhow::anyhow!("Account not found: {account_id}")))?;

        enum ProbeLease {
            SameAccountSlot { slot_id: usize, tab: CdpTab },
            BorrowedSlot {
                slot_id: usize,
                tab: CdpTab,
                restore_url: Option<String>,
                keep_for_target: bool,
            },
            ExistingTarget { tab: CdpTab },
            FreshBackgroundTab { tab: CdpTab },
        }

        // 1. Prefer an already-warm idle slot for the exact same account (0ms tab open, 0 visual flash).
        let mut lease: Option<ProbeLease> = {
            let mut slots = self.tab_slots.lock().await;
            if let Some(s) = slots
                .iter_mut()
                .find(|s| !s.in_use && s.account_id == target.id)
            {
                s.in_use = true;
                s.last_used = Instant::now();
                Some(ProbeLease::SameAccountSlot {
                    slot_id: s.id,
                    tab: s.tab.clone(),
                })
            } else {
                None
            }
        };

        if let Some(ProbeLease::SameAccountSlot { slot_id, ref tab }) = lease {
            if !tab_is_alive(tab).await {
                self.remove_slot(slot_id).await;
                lease = None;
            }
        }

        // 2. Otherwise check if an unmanaged Gemini page target for this authuser is already open.
        if lease.is_none() {
            let busy_ids: std::collections::HashSet<String> = {
                let slots = self.tab_slots.lock().await;
                slots
                    .iter()
                    .filter(|s| s.in_use)
                    .map(|s| s.tab.target_id.clone())
                    .collect()
            };
            if let Ok(targets) = self.browser.list_targets().await {
                for item in targets {
                    if item.target_type != "page"
                        || !item.url.contains("gemini.google.com")
                        || item.url.contains("/sorry/")
                        || busy_ids.contains(&item.id)
                    {
                        continue;
                    }
                    let item_slot =
                        crate::web::accounts::extract_authuser_from_url(&item.url).unwrap_or(0);
                    if item_slot == target.authuser {
                        if let Ok(tab) = self.browser.attach_tab(&item.id).await {
                            lease = Some(ProbeLease::ExistingTarget { tab });
                            break;
                        }
                    }
                }
            }
        }

        // 3. During background silent patrol, on single-window Gemini.exe desktop, or when the pool
        //    is already at max_tabs, borrow an idle warm slot in-place (prefer unpinned slots first).
        let is_gemini_desktop = self.browser.host_info().kind.is_gemini_desktop();
        if lease.is_none() {
            let borrowed = {
                let mut slots = self.tab_slots.lock().await;
                let should_borrow =
                    silent_idle_only || is_gemini_desktop || slots.len() >= self.max_tabs;
                if should_borrow {
                    let chosen_idx = slots
                        .iter()
                        .position(|s| !s.in_use && s.current_session.is_none())
                        .or_else(|| {
                            if silent_idle_only {
                                None
                            } else {
                                slots.iter().position(|s| !s.in_use)
                            }
                        });
                    if let Some(idx) = chosen_idx {
                        let s = &mut slots[idx];
                        s.in_use = true;
                        s.last_used = Instant::now();
                        let keep_for_target = s.current_session.is_none();
                        let restore_url = if keep_for_target {
                            // Clear previous account ownership immediately before cross-account
                            // navigation so a failed or LoginRequired probe can never hand a
                            // wrong-account page back to the previous healthy account.
                            s.account_id.clear();
                            s.current_url = None;
                            s.is_blank = false;
                            None
                        } else {
                            s.current_url.clone()
                        };
                        Some((s.id, s.tab.clone(), restore_url, keep_for_target))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some((slot_id, tab, restore_url, keep_for_target)) = borrowed {
                if tab_is_alive(&tab).await && tab.navigate(&target.app_url).await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    lease = Some(ProbeLease::BorrowedSlot {
                        slot_id,
                        tab,
                        restore_url,
                        keep_for_target,
                    });
                } else {
                    self.remove_slot(slot_id).await;
                }
            }
        }

        // 4. For background silent patrol in headed mode, never pop a new window/tab if no idle tab exists.
        let lease = match lease {
            Some(l) => l,
            None => {
                if silent_idle_only && !self.browser.is_headless() {
                    return Ok(ProbeQuotaOutcome::SkippedNoIdleTab);
                }
                let tab = self.browser.create_tab(&target.app_url).await?;
                ProbeLease::FreshBackgroundTab { tab }
            }
        };

        let reused_tab = !matches!(lease, ProbeLease::FreshBackgroundTab { .. });

        let tab = match &lease {
            ProbeLease::SameAccountSlot { tab, .. }
            | ProbeLease::BorrowedSlot { tab, .. }
            | ProbeLease::ExistingTarget { tab }
            | ProbeLease::FreshBackgroundTab { tab } => tab,
        };

        let deadline = Instant::now() + Duration::from_secs(20);
        let composer_res = if composer_is_ready(tab).await {
            Ok(())
        } else {
            wait_for_composer(tab, deadline).await
        };

        let rel_target_id = target.id.clone();
        let rel_target_url = target.app_url.clone();
        let release_lease = |lease: ProbeLease, healthy_for_pool: bool| async move {
            match lease {
                ProbeLease::SameAccountSlot { slot_id, .. } => {
                    self.release_slot_idle(slot_id).await;
                }
                ProbeLease::BorrowedSlot {
                    slot_id,
                    tab,
                    restore_url,
                    keep_for_target,
                } => {
                    if let Some(url) = restore_url {
                        if tab.navigate(&url).await.is_err() {
                            let mut slots = self.tab_slots.lock().await;
                            if let Some(s) = slots.iter_mut().find(|s| s.id == slot_id) {
                                s.account_id.clear();
                                s.current_session = None;
                                s.current_url = None;
                                s.is_blank = false;
                            }
                        }
                    } else if keep_for_target && healthy_for_pool {
                        let mut slots = self.tab_slots.lock().await;
                        if let Some(s) = slots.iter_mut().find(|s| s.id == slot_id) {
                            s.account_id = rel_target_id;
                            s.current_url = Some(rel_target_url);
                            s.is_blank = true;
                        }
                    } else if keep_for_target {
                        let mut slots = self.tab_slots.lock().await;
                        if let Some(s) = slots.iter_mut().find(|s| s.id == slot_id) {
                            s.account_id.clear();
                            s.current_session = None;
                            s.current_url = None;
                            s.is_blank = false;
                        }
                    }
                    self.release_slot_idle(slot_id).await;
                }
                ProbeLease::ExistingTarget { .. } => {
                    // Leave already-open browser tab untouched so nothing flashes or closes.
                }
                ProbeLease::FreshBackgroundTab { tab } => {
                    if healthy_for_pool {
                        let mut slots = self.tab_slots.lock().await;
                        if slots.len() < self.max_tabs {
                            let id = self.next_slot_id.fetch_add(1, Ordering::Relaxed);
                            slots.push(ManagedTabSlot {
                                id,
                                tab,
                                account_id: rel_target_id,
                                current_session: None,
                                current_url: Some(rel_target_url),
                                in_use: false,
                                is_blank: true,
                                task_mode_active: false,
                                last_used: Instant::now(),
                            });
                            return;
                        }
                    }
                    tab.close().await;
                }
            }
        };

        let report = match composer_res {
            Err(BridgeError::LoginRequired(reason)) => AccountQuotaReport {
                account_id: target.id.clone(),
                authuser: target.authuser,
                email: None,
                plan_tier: None,
                active_model: None,
                logged_in: false,
                models: Vec::new(),
                banners: vec![reason],
                reset_hint: None,
                checked_at: now_unix_ts(),
            },
            Err(e) => {
                release_lease(lease, false).await;
                return Err(e);
            }
            Ok(()) => {
                let raw = match probe_tab_quota_dom(tab).await {
                    Ok(val) if val.is_object() => val,
                    Ok(_) => {
                        release_lease(lease, false).await;
                        return Err(BridgeError::CaptureFailed(
                            "配额探测 DOM 返回非对象结果，跳过状态更新以保护现有冷却".into(),
                        ));
                    }
                    Err(e) => {
                        release_lease(lease, false).await;
                        return Err(e);
                    }
                };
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
                let active_model = raw
                    .get("activeModel")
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
                    if let Some((_, hint, _)) = crate::web::accounts::detect_quota_exhaustion(b) {
                        if reset_hint.is_none() {
                            reset_hint = hint;
                        }
                    }
                }
                for m in &models {
                    if m.status == "limited" || m.status == "disabled" {
                        if let Some(ref note) = m.note {
                            if let Some((_, hint, _)) =
                                crate::web::accounts::detect_quota_exhaustion(note)
                            {
                                if reset_hint.is_none() {
                                    reset_hint = hint;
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
                    active_model,
                    logged_in: true,
                    models,
                    banners,
                    reset_hint,
                    checked_at: now_unix_ts(),
                }
            }
        };

        let healthy = report.logged_in;
        release_lease(lease, healthy).await;
        self.accounts.update_quota_report(&target.id, report.clone());
        Ok(ProbeQuotaOutcome::Probed { report, reused_tab })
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
                        active_model: None,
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

    /// Scan Chrome profile slots `/u/0/app` .. `/u/{max_slots-1}/app` using a single reusable
    /// background tab (or idle slot) to avoid multi-window flashing.
    pub async fn discover_signed_in_accounts(&self, max_slots: u32) -> Vec<AccountSnapshot> {
        let mut seen_emails: std::collections::HashSet<String> = std::collections::HashSet::new();
        let slots = max_slots.clamp(1, 6);

        // Borrow an idle unpinned slot if available, else open a single background tab once.
        let borrowed_slot = {
            let mut tab_slots = self.tab_slots.lock().await;
            if let Some(s) = tab_slots
                .iter_mut()
                .find(|s| !s.in_use && s.current_session.is_none())
            {
                s.in_use = true;
                s.last_used = Instant::now();
                Some((s.id, s.tab.clone(), s.current_url.clone()))
            } else {
                None
            }
        };

        let (probe_tab, restore_slot) = if let Some((sid, tab, orig_url)) = borrowed_slot {
            if tab_is_alive(&tab).await {
                (tab, Some((sid, orig_url)))
            } else {
                self.remove_slot(sid).await;
                let Ok(fresh) = self.browser.create_tab("https://gemini.google.com/u/0/app").await else {
                    return self.accounts.list_snapshots();
                };
                (fresh, None)
            }
        } else {
            let Ok(fresh) = self.browser.create_tab("https://gemini.google.com/u/0/app").await else {
                return self.accounts.list_snapshots();
            };
            (fresh, None)
        };

        for slot in 0..slots {
            let url = format!("https://gemini.google.com/u/{slot}/app");
            if slot > 0 || restore_slot.is_some() {
                if probe_tab.navigate(&url).await.is_err() {
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(320)).await;
            }
            let deadline = Instant::now() + Duration::from_secs(12);
            if wait_for_composer(&probe_tab, deadline).await.is_ok() {
                let raw = probe_tab_identity_dom(&probe_tab).await.unwrap_or(Value::Null);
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

                let final_url = get_current_url(&probe_tab).await.unwrap_or_default();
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
        }

        if let Some((sid, orig_url)) = restore_slot {
            let back_url = orig_url.unwrap_or_else(|| self.accounts.active_target().app_url);
            let _ = probe_tab.navigate(&back_url).await;
            self.release_slot_idle(sid).await;
        } else {
            probe_tab.close().await;
        }

        self.accounts.list_snapshots()
    }

    async fn wait_for_cooldown(
        &self,
        deadline: Instant,
        cancel: &mut Option<TurnCancelToken>,
    ) -> Result<(), BridgeError> {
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
            tokio::select! {
                biased;
                _ = wait_turn_cancelled(cancel) => {
                    return Err(BridgeError::Cancelled(
                        "Client disconnected during adaptive error cooldown".into(),
                    ));
                }
                _ = tokio::time::sleep(dur) => {}
            }
        }
        Ok(())
    }

    async fn wait_for_pacing(
        &self,
        deadline: Instant,
        cancel: &mut Option<TurnCancelToken>,
    ) -> Result<(), BridgeError> {
        if self.config.min_interval_ms == 0 {
            return Ok(());
        }
        let jitter = random_jitter_ms(200, 700);
        let min_gap = Duration::from_millis(self.config.min_interval_ms + jitter);
        let mut guard = tokio::select! {
            biased;
            _ = wait_turn_cancelled(cancel) => {
                return Err(BridgeError::Cancelled(
                    "Client disconnected while waiting for pacing lock".into(),
                ));
            }
            g = self.last_send_at.lock() => g,
        };
        if let Some(prev) = *guard {
            let elapsed = prev.elapsed();
            if elapsed < min_gap {
                let wait = min_gap - elapsed;
                if Instant::now() + wait >= deadline {
                    return Err(BridgeError::Timeout(
                        "Timed out while waiting for send pacing interval".into(),
                    ));
                }
                tokio::select! {
                    biased;
                    _ = wait_turn_cancelled(cancel) => {
                        return Err(BridgeError::Cancelled(
                            "Client disconnected during pacing wait".into(),
                        ));
                    }
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        }
        *guard = Some(Instant::now());
        Ok(())
    }

    async fn evict_excess_idle_tabs(&self) {
        let to_close: Vec<CdpTab> = {
            let mut slots = self.tab_slots.lock().await;
            if slots.len() <= self.max_tabs {
                return;
            }
            let mut idle_indices: Vec<(usize, Instant)> = slots
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.in_use)
                .map(|(i, s)| (i, s.last_used))
                .collect();
            idle_indices.sort_by_key(|(_, ts)| *ts);
            let excess = slots.len().saturating_sub(self.max_tabs);
            let mut remove_idx: Vec<usize> = idle_indices
                .into_iter()
                .take(excess)
                .map(|(i, _)| i)
                .collect();
            remove_idx.sort_unstable_by(|a, b| b.cmp(a));
            let mut closing = Vec::with_capacity(remove_idx.len());
            for idx in remove_idx {
                let s = slots.remove(idx);
                debug!(
                    "LRU evicting excess idle tab slot #{} ({})",
                    s.id, s.tab.target_id
                );
                closing.push(s.tab);
            }
            closing
        };
        for tab in to_close {
            tab.close().await;
        }
    }

    async fn prune_stale_sessions(&self) {
        let ttl = Duration::from_secs(SESSION_IDLE_TTL_SECS);
        let mut map = self.sessions.lock().await;
        let mut removable: Vec<(String, Instant)> = Vec::new();
        for (k, arc) in map.iter() {
            if let Ok(guard) = arc.try_lock() {
                removable.push((k.clone(), guard.last_used));
            }
        }
        let mut expired = Vec::new();
        for (k, ts) in &removable {
            if ts.elapsed() > ttl {
                expired.push(k.clone());
            }
        }
        for k in expired {
            map.remove(&k);
        }
        if map.len() > MAX_TRACKED_SESSIONS {
            let mut remaining: Vec<(String, Instant)> = removable
                .into_iter()
                .filter(|(k, _)| map.contains_key(k))
                .collect();
            remaining.sort_by_key(|(_, ts)| *ts);
            let excess = map.len().saturating_sub(MAX_TRACKED_SESSIONS);
            for (k, _) in remaining.into_iter().take(excess) {
                map.remove(&k);
            }
        }
    }

    /// Snapshot all pinned sessions for the Harness console.
    pub async fn list_sessions(&self) -> Vec<SessionSnapshot> {
        let entries: Vec<(String, Arc<Mutex<SessionBinding>>)> = {
            let map = self.sessions.lock().await;
            map.iter().map(|(k, v)| (k.clone(), Arc::clone(v))).collect()
        };
        let active_session_keys: std::collections::HashSet<String> = {
            let slots = self.tab_slots.lock().await;
            slots
                .iter()
                .filter_map(|s| s.current_session.clone())
                .collect()
        };

        let mut snapshots = Vec::with_capacity(entries.len());
        for (key, arc) in entries {
            let has_warm = active_session_keys.contains(&key);
            match arc.try_lock() {
                Ok(guard) => {
                    snapshots.push(SessionSnapshot {
                        session_key: key,
                        account_id: guard.account_id.clone(),
                        chat_url: guard.chat_url.clone(),
                        has_warm_tab: has_warm,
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

    /// Remove a pinned session by key (keeping reusable browser tab slots alive for SPA reuse).
    pub async fn close_session(&self, key: &str) -> bool {
        let removed = {
            let mut map = self.sessions.lock().await;
            map.remove(key).is_some()
        };
        if removed {
            let mut slots = self.tab_slots.lock().await;
            for s in slots.iter_mut() {
                if s.current_session.as_deref() == Some(key) {
                    s.current_session = None;
                }
            }
        }
        removed
    }

    /// Close all currently idle managed tabs while keeping pinned session chat URLs intact.
    pub async fn clear_idle_tabs(&self) -> usize {
        let to_close: Vec<CdpTab> = {
            let mut slots = self.tab_slots.lock().await;
            let mut kept = Vec::with_capacity(slots.len());
            let mut closing = Vec::new();
            for slot in slots.drain(..) {
                if slot.in_use {
                    kept.push(slot);
                } else {
                    closing.push(slot.tab);
                }
            }
            *slots = kept;
            closing
        };
        let count = to_close.len();
        for tab in to_close {
            tab.close().await;
        }
        count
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

fn random_jitter_ms(min_ms: u64, max_ms: u64) -> u64 {
    if max_ms <= min_ms {
        return min_ms;
    }
    let bytes = Uuid::new_v4().into_bytes();
    let raw = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    min_ms + (raw % (max_ms - min_ms + 1))
}

#[allow(dead_code)]
async fn sleep_until_or_deadline(dur: Duration, deadline: Instant) -> Result<(), BridgeError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(BridgeError::Timeout(
            "Operation timed out before jitter completed".into(),
        ));
    }
    if dur >= remaining {
        return Err(BridgeError::Timeout(
            "Operation timed out during anti-bot jitter".into(),
        ));
    }
    tokio::time::sleep(dur).await;
    Ok(())
}

async fn sleep_cancellable(
    dur: Duration,
    cancel: &mut Option<TurnCancelToken>,
) -> Result<(), BridgeError> {
    if is_turn_cancelled(cancel) {
        return Err(BridgeError::Cancelled(
            "Client disconnected during tab preparation".into(),
        ));
    }
    tokio::select! {
        biased;
        _ = wait_turn_cancelled(cancel) => {
            Err(BridgeError::Cancelled(
                "Client disconnected during tab preparation".into(),
            ))
        }
        _ = tokio::time::sleep(dur) => Ok(()),
    }
}

async fn sleep_until_or_deadline_cancellable(
    dur: Duration,
    deadline: Instant,
    cancel: &mut Option<TurnCancelToken>,
) -> Result<(), BridgeError> {
    if is_turn_cancelled(cancel) {
        return Err(BridgeError::Cancelled(
            "Client disconnected before jitter completed".into(),
        ));
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(BridgeError::Timeout(
            "Operation timed out before jitter completed".into(),
        ));
    }
    if dur >= remaining {
        return Err(BridgeError::Timeout(
            "Operation timed out during anti-bot jitter".into(),
        ));
    }
    tokio::select! {
        biased;
        _ = wait_turn_cancelled(cancel) => {
            Err(BridgeError::Cancelled(
                "Client disconnected during anti-bot jitter".into(),
            ))
        }
        _ = tokio::time::sleep(dur) => Ok(()),
    }
}

fn is_sorry_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("google.com/sorry") || lower.contains("/sorry/index")
}

const TAB_HEALTH_PROBE_JS: &str = r#"(() => {
    const href = window.location.href || '';
    const host = window.location.hostname || '';
    const bodyText = (document.body && document.body.innerText ? document.body.innerText : '').slice(0, 800);
    if (
        href.includes('/sorry/')
        || href.includes('google.com/sorry')
        || !!document.querySelector('iframe[src*="recaptcha"], #captcha-form, .g-recaptcha')
        || bodyText.includes('计算机网络中存在异常流量')
        || bodyText.toLowerCase().includes('unusual traffic from your computer network')
    ) {
        return {
            ready: false,
            captcha: true,
            loginRequired: false,
            reason: 'Google 触发人机验证 (' + href.slice(0, 96) + ')，已自动进入冷却，请点击「打开浏览器」完成一次验证。'
        };
    }
    const sel = [
        'div.ql-editor[contenteditable="true"]',
        'rich-textarea [contenteditable="true"]',
        '[role="textbox"][contenteditable="true"]',
        'textarea'
    ];
    for (const s of sel) {
        const el = document.querySelector(s);
        if (el && el.offsetParent !== null) {
            return { ready: true, captcha: false, loginRequired: false, reason: '' };
        }
    }
    if (host.includes('accounts.google.com') || href.includes('/ServiceLogin') || href.includes('/signin')) {
        return {
            ready: false,
            captcha: false,
            loginRequired: true,
            reason: 'Redirected to Google Sign-In (' + host + '). Click「打开浏览器」to sign in.'
        };
    }
    if (document.readyState === 'complete') {
        const signInLink = document.querySelector('a[href*="accounts.google.com/ServiceLogin"], a[aria-label*="Sign in"], a[aria-label*="登录"], a[aria-label*="登入"]');
        if (signInLink && signInLink.offsetParent !== null) {
            return {
                ready: false,
                captcha: false,
                loginRequired: true,
                reason: 'Gemini Web is signed out. Click「打开浏览器」to log into your Google account.'
            };
        }
    }
    return { ready: false, captcha: false, loginRequired: false, reason: '' };
})()"#;

async fn inspect_tab_health(tab: &CdpTab) -> TabHealth {
    match tab.eval_json(TAB_HEALTH_PROBE_JS).await {
        Ok(val) => {
            if val.get("captcha").and_then(|v| v.as_bool()).unwrap_or(false) {
                let reason = val
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Google reCAPTCHA / sorry page detected")
                    .to_string();
                TabHealth::Captcha(reason)
            } else if val
                .get("loginRequired")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                let reason = val
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Google account login required")
                    .to_string();
                TabHealth::LoginRequired(reason)
            } else {
                TabHealth::Healthy
            }
        }
        Err(_) => TabHealth::Dead,
    }
}

const TEMP_CHAT_ACTIVE_JS: &str = r#"(() => {
    const isVisible = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
    const btnSelectors = [
        '[data-test-id="temp-chat-button"] button',
        '[data-test-id="temp-chat-button"] a',
        '[data-test-id="temp-chat-button"]',
        'button.temp-chat-button',
        'button[data-test-id*="temporary"]',
        'button[aria-label*="Temporary chat"]',
        'button[aria-label*="临时对话"]',
        'button[aria-label*="临时聊天"]',
        'button[aria-label*="臨時對話"]'
    ];
    for (const s of btnSelectors) {
        const el = document.querySelector(s);
        if (isVisible(el)) {
            if (
                el.getAttribute('aria-pressed') === 'true'
                || el.getAttribute('aria-selected') === 'true'
                || el.classList.contains('active')
                || el.classList.contains('selected')
            ) {
                return true;
            }
        }
    }
    const main = document.querySelector('main, chat-window, .chat-container') || document.body;
    const text = (main && main.innerText ? main.innerText : '').slice(0, 1200);
    const lower = text.toLowerCase();
    return (
        text.includes('临时对话')
        || text.includes('臨時對話')
        || text.includes('不会显示在近期活动中')
        || text.includes('不會顯示在近期活動中')
        || lower.includes('temporary chat')
        || lower.includes("won't appear in recent")
    );
})()"#;

async fn is_temporary_chat_active(tab: &CdpTab) -> bool {
    tab.eval_json(TEMP_CHAT_ACTIVE_JS)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

const CLICK_TEMP_CHAT_JS: &str = r#"(() => {
    const isVisible = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
    const clickTarget = (el) => {
        const rect = el.getBoundingClientRect();
        el.click();
        return { clicked: true, x: rect.left + rect.width / 2, y: rect.top + rect.height / 2, w: rect.width, h: rect.height };
    };

    const directSelectors = [
        '[data-test-id="temp-chat-button"] button',
        '[data-test-id="temp-chat-button"] a',
        '[data-test-id="temp-chat-button"]',
        'button.temp-chat-button',
        'a.temp-chat-button',
        'button[data-test-id*="temporary"]',
        'a[data-test-id*="temporary"]'
    ];
    for (const s of directSelectors) {
        const el = document.querySelector(s);
        if (isVisible(el) && !el.disabled && el.getAttribute('aria-disabled') !== 'true') {
            return clickTarget(el);
        }
    }

    const keywords = ['temporary chat', 'temp chat', '临时对话', '临时聊天', '臨時對話', '臨時聊天', '无痕对话', '無痕對話'];
    const candidates = Array.from(document.querySelectorAll('button, a, [role="button"]'));
    for (const el of candidates) {
        if (!isVisible(el) || el.disabled || el.getAttribute('aria-disabled') === 'true') continue;
        const aria = (el.getAttribute('aria-label') || el.getAttribute('mattooltip') || el.getAttribute('title') || '').trim().toLowerCase();
        if (aria && keywords.some(k => aria.includes(k))) {
            return clickTarget(el);
        }
        const icon = el.querySelector('mat-icon[fonticon="chat_dashed"], mat-icon[data-mat-icon-name="chat_dashed"], mat-icon[fonticon="temp_chat"], mat-icon[data-mat-icon-name="temp_chat"]');
        if (icon) {
            return clickTarget(el);
        }
        const txt = (el.innerText || '').trim().toLowerCase();
        if (txt && keywords.some(k => txt === k || txt.includes(k))) {
            return clickTarget(el);
        }
    }
    return { clicked: false };
})()"#;

const EXPAND_SIDEBAR_IF_COLLAPSED_JS: &str = r#"(() => {
    const isVisible = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
    const btn = document.querySelector(
        'button[data-test-id="side-nav-menu-button"], button[aria-label*="Main menu"], button[aria-label*="主菜单"], button[aria-label*="主選單"], button[aria-label*="Expand menu"], button[aria-label*="展开菜单"]'
    );
    if (isVisible(btn) && btn.getAttribute('aria-expanded') === 'false') {
        btn.click();
        return true;
    }
    return false;
})()"#;

/// Attempt to switch the current tab into Gemini Web's Temporary Chat (临时对话) mode
/// so automated conversations do not clutter sidebar Recent history.
/// Returns `true` if Temporary Chat is active (and composer is ready with 0 replies).
async fn ensure_temporary_chat(
    tab: &CdpTab,
    deadline: Instant,
    cancel: &mut Option<TurnCancelToken>,
) -> Result<bool, BridgeError> {
    if is_turn_cancelled(cancel) {
        return Err(BridgeError::Cancelled(
            "Client disconnected before temporary chat switch".into(),
        ));
    }
    if count_model_responses(tab).await.unwrap_or(1) == 0 && is_temporary_chat_active(tab).await {
        return Ok(true);
    }

    let mut res = tab.eval_json(CLICK_TEMP_CHAT_JS).await.unwrap_or(Value::Null);
    if !res.get("clicked").and_then(|v| v.as_bool()).unwrap_or(false) {
        // Sidebar might be collapsed; try expanding it once and retry.
        if tab
            .eval_json(EXPAND_SIDEBAR_IF_COLLAPSED_JS)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            sleep_cancellable(Duration::from_millis(220), cancel).await?;
            res = tab.eval_json(CLICK_TEMP_CHAT_JS).await.unwrap_or(Value::Null);
        }
    }

    if !res.get("clicked").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Ok(false);
    }

    let clicked_at = Instant::now();
    let wait_until = (clicked_at + Duration::from_secs(3)).min(deadline);
    let mut tried_cdp_click = false;
    while Instant::now() < wait_until {
        sleep_cancellable(Duration::from_millis(120), cancel).await?;
        let active = is_temporary_chat_active(tab).await;
        if active {
            let replies = count_model_responses(tab).await.unwrap_or(1);
            if replies == 0 && composer_is_ready(tab).await {
                sleep_cancellable(Duration::from_millis(180), cancel).await?;
                if is_temporary_chat_active(tab).await {
                    debug!("Temporary Chat (临时对话) activated on tab {}", tab.target_id);
                    return Ok(true);
                }
            }
            // State already confirms activation: never fire a same-coordinate fallback click
            // that could toggle Temporary Chat back off.
            continue;
        }
        if should_fire_temp_chat_cdp_fallback(
            tried_cdp_click,
            active,
            clicked_at.elapsed().as_millis() as u64,
            TEMP_CHAT_CDP_FALLBACK_DEBOUNCE_MS,
        ) {
            // Re-verify immediately before the single trusted CDP fallback click.
            if is_temporary_chat_active(tab).await {
                continue;
            }
            tried_cdp_click = true;
            let x = res.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let y = res.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let w = res.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let h = res.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if w > 2.0 && h > 2.0 {
                let _ = tab.click_point(x, y).await;
            }
        }
    }
    // State is authoritative: only report success when Temporary Chat is actually active.
    Ok(count_model_responses(tab).await.unwrap_or(1) == 0
        && composer_is_ready(tab).await
        && is_temporary_chat_active(tab).await)
}

/// Switch an existing Gemini Web tab to a fresh blank conversation by clicking the in-page
///「临时对话 / Temporary chat」(when `prefer_temp_chat` is true) or「新对话 / New chat」SPA button.
/// Falls back to in-tab navigation to `app_url` only if the button is absent or does not clear.
async fn click_new_chat_button(
    tab: &CdpTab,
    app_url: &str,
    prefer_temp_chat: bool,
    deadline: Instant,
    cancel: &mut Option<TurnCancelToken>,
) -> Result<bool, BridgeError> {
    if prefer_temp_chat {
        if ensure_temporary_chat(tab, deadline, cancel).await? {
            return Ok(true);
        }
        debug!(
            "Temporary Chat button unavailable on tab {}; falling back to standard「新对话」",
            tab.target_id
        );
    }

    // Fast-path: if already on a clean blank chat with 0 replies and ready composer, skip clicking.
    let already_blank =
        count_model_responses(tab).await.unwrap_or(1) == 0 && composer_is_ready(tab).await;
    if already_blank {
        return Ok(true);
    }

    let click_js = r#"(() => {
        const isVisible = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
        const clickTarget = (el) => {
            const rect = el.getBoundingClientRect();
            el.click();
            return { clicked: true, x: rect.left + rect.width / 2, y: rect.top + rect.height / 2, w: rect.width, h: rect.height };
        };

        const directSelectors = [
            '[data-test-id="new-chat-button"] button',
            '[data-test-id="new-chat-button"] a',
            '[data-test-id="new-chat-button"]',
            'button.new-chat-button',
            'a.new-chat-button'
        ];
        for (const s of directSelectors) {
            const el = document.querySelector(s);
            if (isVisible(el) && !el.disabled && el.getAttribute('aria-disabled') !== 'true') {
                return clickTarget(el);
            }
        }

        const keywords = ['new chat', 'start new chat', '发起新对话', '新对话', '新建对话', '新增對話', '開啟新對話'];
        const candidates = Array.from(document.querySelectorAll('button, a, [role="button"]'));
        for (const el of candidates) {
            if (!isVisible(el) || el.disabled || el.getAttribute('aria-disabled') === 'true') continue;
            const aria = (el.getAttribute('aria-label') || el.getAttribute('mattooltip') || el.getAttribute('title') || '').trim().toLowerCase();
            if (aria && keywords.some(k => aria.includes(k))) {
                return clickTarget(el);
            }
            const icon = el.querySelector('mat-icon[fonticon="edit_square"], mat-icon[data-mat-icon-name="edit_square"]');
            if (icon) {
                return clickTarget(el);
            }
            const txt = (el.innerText || '').trim().toLowerCase();
            if (txt && keywords.some(k => txt === k)) {
                return clickTarget(el);
            }
        }
        return { clicked: false };
    })()"#;

    let res = tab.eval_json(click_js).await.unwrap_or(Value::Null);
    let clicked = res.get("clicked").and_then(|v| v.as_bool()).unwrap_or(false);
    if clicked {
        let wait_until = (Instant::now() + Duration::from_secs(4)).min(deadline);
        let mut tried_cdp_click = false;
        while Instant::now() < wait_until {
            sleep_cancellable(Duration::from_millis(160), cancel).await?;
            if count_model_responses(tab).await.unwrap_or(1) == 0 && composer_is_ready(tab).await {
                // Brief settle so Angular finishes binding the fresh composer before submit_prompt.
                sleep_cancellable(Duration::from_millis(180), cancel).await?;
                debug!(
                    "In-page「新对话」SPA switch succeeded on tab {}",
                    tab.target_id
                );
                return Ok(true);
            }
            if !tried_cdp_click {
                tried_cdp_click = true;
                let x = res.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let y = res.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let w = res.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let h = res.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
                if w > 2.0 && h > 2.0 {
                    let _ = tab.click_point(x, y).await;
                }
            }
        }
    }

    // Fallback: navigate the SAME existing tab to `app_url` (still zero new tabs created).
    debug!(
        "In-page New Chat button unavailable or slow; navigating existing tab {} to {app_url}",
        tab.target_id
    );
    tab.navigate(app_url).await?;
    // Allow Chrome to unload the old page DOM before `wait_for_composer` probes.
    sleep_cancellable(Duration::from_millis(450), cancel).await?;
    Ok(false)
}

async fn wait_for_composer(tab: &CdpTab, deadline: Instant) -> Result<(), BridgeError> {
    let mut login_hits = 0usize;
    loop {
        if Instant::now() >= deadline {
            return Err(BridgeError::Timeout(
                "Timed out waiting for Gemini Web composer (check Chrome login)".into(),
            ));
        }
        match tab.eval_json(TAB_HEALTH_PROBE_JS).await {
            Ok(val) => {
                if val.get("captcha").and_then(|v| v.as_bool()).unwrap_or(false) {
                    let detail = val
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Google reCAPTCHA / sorry page detected")
                        .to_string();
                    return Err(BridgeError::Blocked {
                        reason: "CAPTCHA_REQUIRED".into(),
                        detail,
                    });
                }
                if val.get("ready").and_then(|v| v.as_bool()).unwrap_or(false) {
                    return Ok(());
                }
                if val
                    .get("loginRequired")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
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

pub fn normalize_thinking_level(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim().to_ascii_lowercase();
    match s.as_str() {
        "low" | "minimal" | "低" => Some("low".to_string()),
        "medium" | "med" | "中" => Some("medium".to_string()),
        "high" | "max" | "xhigh" | "ultrathink" | "高" => Some("high".to_string()),
        _ => None,
    }
}

/// Map normalized thinking level to Gemini Web `/v1/processSession` Protobuf enum:
/// - `0`: auto / untouched
/// - `1`: Low (`低` — hardcoded by Task mode UI)
/// - `4`: Medium (`中`)
/// - `2`: High (`高 超级详尽`)
pub fn thinking_level_to_proto_enum(level: Option<&str>) -> u8 {
    match normalize_thinking_level(level).as_deref() {
        Some("low") => 1,
        Some("medium") => 4,
        Some("high") => 2,
        _ => 0,
    }
}

/// Reverse-map Gemini Web `/v1/processSession` Protobuf thinking enum back to standard effort.
pub fn proto_enum_to_thinking_level(val: u8) -> Option<&'static str> {
    match val {
        1 => Some("low"),
        4 => Some("medium"),
        2 => Some("high"),
        _ => None,
    }
}

/// Map Gemini Web picker pill text / aria-label to canonical `gemini-4-*` model ID.
pub fn map_picker_label_to_model_id(label: &str) -> Option<&'static str> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    if low.contains("carbon") || low.contains("ultra") {
        Some("gemini-4-carbon")
    } else if low.contains("hydrogen") || trimmed.contains('氢') {
        Some("gemini-4-hydrogen")
    } else if low.contains("neon")
        || low.contains("thinking")
        || low.contains("pro")
        || trimmed.contains("思考")
    {
        Some("gemini-4-neon")
    } else if low.contains("helium")
        || low.contains("fast")
        || low.contains("flash")
        || trimmed.contains("快速")
        || trimmed.contains('氦')
    {
        Some("gemini-4-helium")
    } else {
        None
    }
}

/// Zero-click DOM read (< 2ms, no menu popup) of the active Gemini Web model pill.
async fn detect_active_web_model(tab: &CdpTab, requested_model: &str) -> String {
    let script = r#"(() => {
        const picker = document.querySelector(
            '[data-test-id="bard-mode-menu-button"], ' +
            '.pill-ui-logo-container button.input-area-switch, ' +
            '.trailing-actions-wrapper.with-model-picker button.input-area-switch, ' +
            'button.input-area-switch[aria-label*="模式"], ' +
            'button.input-area-switch[aria-label*="mode" i], ' +
            'bard-mode-switcher button, ' +
            'button[aria-label*="模式选择器"], ' +
            'button[aria-label*="mode picker" i]'
        );
        if (!picker) return '';
        const aria = (picker.getAttribute('aria-label') || '').trim();
        const txt = (picker.innerText || '').replace(/\s+/g, ' ').trim();
        const mCn = aria.match(/当前模式为[“"']?([^”"']+)[”"']?/);
        const mEn = aria.match(/current mode is ["'“]?([^"'”]+)["'”]?/i);
        if (mCn && mCn[1]) return mCn[1].trim() + ' ' + txt;
        if (mEn && mEn[1]) return mEn[1].trim() + ' ' + txt;
        return (txt + ' ' + aria).trim();
    })()"#;
    if let Ok(val) = tab.eval_json(script).await {
        if let Some(lbl) = val.as_str() {
            if let Some(mapped) = map_picker_label_to_model_id(lbl) {
                return mapped.to_string();
            }
        }
    }
    requested_model.to_string()
}

/// Read the actual `/v1/processSession` wire-level thinking enum observed or injected on this tab.
async fn resolve_wire_thinking_level(
    tab: &CdpTab,
    effective_thinking: Option<&str>,
    task_mode_active: bool,
    served_model: &str,
) -> Option<String> {
    let read_observed = || async {
        tab.eval_json("Number(window.__gbLastSentThinkingEnum || 0)")
            .await
            .ok()
            .and_then(|v| v.as_u64())
            .map(|n| n as u8)
            .unwrap_or(0)
    };
    let mut observed = read_observed().await;
    // If a thinking level was requested but the request hook has not yet observed the
    // outgoing payload, poll briefly so Chat mode can report the real wire enum.
    if observed == 0 && effective_thinking.is_some() {
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            observed = read_observed().await;
            if observed > 0 {
                break;
            }
        }
    }
    resolve_effort_from_observation(
        observed,
        effective_thinking,
        task_mode_active,
        served_model,
    )
}

fn resolve_effort_from_observation(
    observed_enum: u8,
    effective_thinking: Option<&str>,
    task_mode_active: bool,
    served_model: &str,
) -> Option<String> {
    if let Some(mapped) = proto_enum_to_thinking_level(observed_enum) {
        return Some(mapped.to_string());
    }
    if let Some(eff) = effective_thinking.and_then(|s| normalize_thinking_level(Some(s))) {
        return Some(eff);
    }
    if task_mode_active && !served_model.eq_ignore_ascii_case("gemini-4-helium") {
        return Some("low".to_string());
    }
    None
}

fn thinking_native_level_for_mode(
    task_mode_active: bool,
    effective_thinking: Option<&str>,
) -> Option<&str> {
    if task_mode_active {
        None
    } else {
        effective_thinking
    }
}

fn thinking_protocol_write_allowed(task_mode_active: bool) -> bool {
    task_mode_active
}

fn build_thinking_protocol_hook_script(target_enum: u8, allow_write: bool) -> String {
    let allow_write_js = if allow_write { "true" } else { "false" };
    format!(
        r#"(() => {{
            window.__gbAllowThinkingWrite = {allow_write_js};
            window.__gbTargetThinkingEnum = {target_enum};
            window.__gbLastSentThinkingEnum = 0;
            if (window.__gbThinkingHookInstalled) {{
                return window.__gbTargetThinkingEnum;
            }}
            window.__gbThinkingHookInstalled = true;

            const b64ToBytes = (b64) => {{
                const std = b64.replace(/-/g, '+').replace(/_/g, '/');
                const pad = std.length % 4 === 0 ? std : std + '='.repeat(4 - (std.length % 4));
                const bin = atob(pad);
                const arr = new Uint8Array(bin.length);
                for (let i = 0; i < bin.length; i++) arr[i] = bin.charCodeAt(i);
                return arr;
            }};
            const bytesToB64 = (bytes) => {{
                let s = '';
                for (let i = 0; i < bytes.length; i++) s += String.fromCharCode(bytes[i]);
                return btoa(s);
            }};
            const visitVarintAtPath = (bytes, start, end, path, idx, newVal) => {{
                let i = start, count = 0, lastRead = 0;
                while (i < end) {{
                    let tag = 0, shift = 0;
                    while (i < end) {{
                        const b = bytes[i++];
                        tag |= (b & 0x7f) << shift;
                        if ((b & 0x80) === 0) break;
                        shift += 7;
                    }}
                    const fn = tag >>> 3, wt = tag & 7;
                    if (fn === 0) break;
                    if (wt === 0) {{
                        const valStart = i;
                        let v = 0, vShift = 0;
                        while (i < end) {{
                            const b = bytes[i++];
                            v |= (b & 0x7f) << vShift;
                            if ((b & 0x80) === 0) break;
                            vShift += 7;
                        }}
                        if (idx === path.length - 1 && fn === path[idx]) {{
                            lastRead = v;
                            if (newVal > 0 && (i - valStart) === 1) {{
                                bytes[valStart] = newVal & 0x7f;
                                lastRead = newVal & 0x7f;
                            }}
                            count++;
                        }}
                    }} else if (wt === 2) {{
                        let len = 0, lShift = 0;
                        while (i < end) {{
                            const b = bytes[i++];
                            len |= (b & 0x7f) << lShift;
                            if ((b & 0x80) === 0) break;
                            lShift += 7;
                        }}
                        const subEnd = Math.min(end, i + len);
                        if (idx < path.length - 1 && fn === path[idx]) {{
                            const sub = visitVarintAtPath(bytes, i, subEnd, path, idx + 1, newVal);
                            count += sub.count;
                            if (sub.lastRead > 0) lastRead = sub.lastRead;
                        }}
                        i = subEnd;
                    }} else if (wt === 5) {{ i += 4; }}
                    else if (wt === 1) {{ i += 8; }}
                    else {{ break; }}
                }}
                return {{ count, lastRead }};
            }};

            const origOpen = XMLHttpRequest.prototype.open;
            const origSend = XMLHttpRequest.prototype.send;
            XMLHttpRequest.prototype.open = function(method, url, ...rest) {{
                let finalUrl = String(url);
                const allowWrite = Boolean(window.__gbAllowThinkingWrite);
                const lvl = Number(window.__gbTargetThinkingEnum || 0);
                const isProcHeaders = finalUrl.includes('processSession') && finalUrl.includes('httpHeaders=');
                if (isProcHeaders) {{
                    try {{
                        const inspectHeaders = (dec, mutate) => dec.replace(/(x-goog-ext-525001261-bin:)([^\r\n]+)/i, (full, prefix, b64) => {{
                            const bytes = b64ToBytes(b64.trim());
                            const newVal = (mutate && allowWrite && lvl > 0) ? lvl : 0;
                            const res = visitVarintAtPath(bytes, 0, bytes.length, [16], 0, newVal);
                            if (res.lastRead > 0) window.__gbLastSentThinkingEnum = res.lastRead;
                            if (mutate && allowWrite && lvl > 0 && res.count > 0) {{
                                window.__gbLastSentThinkingEnum = lvl;
                                return prefix + bytesToB64(bytes);
                            }}
                            return full;
                        }});
                        if (allowWrite && lvl > 0) {{
                            finalUrl = finalUrl.replace(/(\$httpHeaders|httpHeaders)=([^&]+)/, (full, key, enc) => {{
                                try {{
                                    const dec = decodeURIComponent(enc);
                                    const updated = inspectHeaders(dec, true);
                                    return key + '=' + encodeURIComponent(updated);
                                }} catch (_) {{ return full; }}
                            }});
                        }} else {{
                            // Chat / read-only: inspect a decoded copy without mutating the URL.
                            const m = finalUrl.match(/(?:\$httpHeaders|httpHeaders)=([^&]+)/);
                            if (m) {{
                                try {{ inspectHeaders(decodeURIComponent(m[1]), false); }} catch (_) {{}}
                            }}
                        }}
                    }} catch (_) {{}}
                }}
                this.__gbProcSession = finalUrl.includes('processSession');
                return origOpen.call(this, method, finalUrl, ...rest);
            }};
            XMLHttpRequest.prototype.send = function(body) {{
                let finalBody = body;
                const allowWrite = Boolean(window.__gbAllowThinkingWrite);
                const lvl = Number(window.__gbTargetThinkingEnum || 0);
                if (this.__gbProcSession && typeof body === 'string' && body.includes('___data__=')) {{
                    try {{
                        finalBody = body.replace(/(req\d+___data__)=([^&]+)/g, (full, key, enc) => {{
                            const bytes = b64ToBytes(decodeURIComponent(enc));
                            if (bytes.length > 200) {{
                                const newVal = (allowWrite && lvl > 0) ? lvl : 0;
                                const res = visitVarintAtPath(bytes, 0, bytes.length, [1, 8, 5, 1, 81], 0, newVal);
                                if (res.lastRead > 0) window.__gbLastSentThinkingEnum = res.lastRead;
                                if (allowWrite && lvl > 0 && res.count > 0) {{
                                    window.__gbLastSentThinkingEnum = lvl;
                                    return key + '=' + encodeURIComponent(bytesToB64(bytes));
                                }}
                            }}
                            return full;
                        }});
                    }} catch (_) {{}}
                }}
                return origSend.call(this, finalBody);
            }};

            const origFetch = window.fetch;
            window.fetch = function(input, init) {{
                const allowWrite = Boolean(window.__gbAllowThinkingWrite);
                const lvl = Number(window.__gbTargetThinkingEnum || 0);
                if (init && init.headers) {{
                    try {{
                        const inspectOrPatchJspb = (raw) => {{
                            const arr = JSON.parse(raw);
                            if (Array.isArray(arr) && arr.length > 15) {{
                                if (allowWrite && lvl > 0) {{
                                    arr[15] = lvl;
                                    window.__gbLastSentThinkingEnum = lvl;
                                    return JSON.stringify(arr);
                                }} else if (typeof arr[15] === 'number' && arr[15] > 0) {{
                                    window.__gbLastSentThinkingEnum = arr[15];
                                }}
                            }}
                            return raw;
                        }};
                        if (init.headers instanceof Headers && init.headers.has('x-goog-ext-525001261-jspb')) {{
                            init.headers.set('x-goog-ext-525001261-jspb', inspectOrPatchJspb(init.headers.get('x-goog-ext-525001261-jspb')));
                        }} else if (typeof init.headers === 'object') {{
                            for (const k of Object.keys(init.headers)) {{
                                if (k.toLowerCase() === 'x-goog-ext-525001261-jspb') {{
                                    init.headers[k] = inspectOrPatchJspb(init.headers[k]);
                                }}
                            }}
                        }}
                    }} catch (_) {{}}
                }}
                return origFetch.apply(this, arguments);
            }};
            return Number(window.__gbTargetThinkingEnum || 0);
        }})()"#
    )
}

/// Install or update an idempotent in-page XHR/fetch Protobuf hook that:
/// - Observes the actual outgoing thinking level (`window.__gbLastSentThinkingEnum`, even in `Auto` mode)
/// - Only in Task (`任务`) mode allows in-place rewrite of existing f16/f81/arr[15] when `allow_write` is true
/// - In Chat (`对话`) mode is strictly read-only observation (never appends f16 or rewrites f81/URL/body/jspb).
async fn apply_thinking_protocol_override(
    tab: &CdpTab,
    thinking_level: Option<&str>,
    allow_write: bool,
) -> Result<(), BridgeError> {
    let target_enum = if allow_write {
        thinking_level_to_proto_enum(thinking_level)
    } else {
        0
    };
    let script = build_thinking_protocol_hook_script(target_enum, allow_write);
    let _ = tab.eval_json(&script).await;
    Ok(())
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
            const isVis = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
            const menuItems = () => Array.from(document.querySelectorAll(
                '.cdk-overlay-container [role="menuitem"], .cdk-overlay-container [role="option"], ' +
                '.cdk-overlay-container [role="menuitemradio"], .cdk-overlay-container [role="radio"], ' +
                '.cdk-overlay-container button'
            )).filter(isVis);
            const waitMenuItems = async () => {{
                let items = [];
                for (let i = 0; i < 10; i++) {{
                    await sleep(30);
                    items = menuItems();
                    if (items.length > 0) return items;
                }}
                return items;
            }};
            const picker = document.querySelector('[data-test-id="bard-mode-menu-button"], .pill-ui-logo-container button.input-area-switch, .trailing-actions-wrapper.with-model-picker button.input-area-switch, button.input-area-switch[aria-label*="模式"], button.input-area-switch[aria-label*="mode" i], bard-mode-switcher button, button[aria-label*="模式选择器"], button[aria-label*="mode picker" i]');
            if (!picker) return false;

            const currentLabel = (picker.innerText || picker.getAttribute('aria-label') || '').trim().toLowerCase();
            const modelAlreadySelected = kws.length === 0 || kws.some(k => currentLabel.includes(k.toLowerCase()));
            if (modelAlreadySelected && !thinking) {{
                return true;
            }}

            await closeOverlays();
            picker.click();
            let items = await waitMenuItems();

            if (!modelAlreadySelected && kws.length > 0) {{
                for (const item of items) {{
                    const txt = (item.innerText || item.getAttribute('aria-label') || '').trim();
                    if (kws.some(k => txt.toLowerCase().includes(k.toLowerCase()))) {{
                        item.click();
                        await sleep(80);
                        break;
                    }}
                }}
            }}

            if (thinking) {{
                const map = {{ low: ['低', 'low'], medium: ['中', 'medium'], high: ['高', 'high'] }};
                const tKws = map[thinking.toLowerCase()] || [];
                const cleanItemText = (item) => {{
                    const clone = item.cloneNode(true);
                    clone.querySelectorAll('mat-icon, .mat-icon, svg').forEach(n => n.remove());
                    return (clone.textContent || item.innerText || item.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim();
                }};
                const findThinking = (list) => {{
                    for (const item of list) {{
                        const raw = cleanItemText(item);
                        if (!raw || raw.length > 40) continue;
                        const low = raw.toLowerCase();
                        for (const k of tKws) {{
                            const kl = k.toLowerCase();
                            const cjk = /[\u4e00-\u9fff]/.test(kl);
                            if (low === kl
                                || (cjk && low.startsWith(kl))
                                || low.startsWith(kl + ' ')
                                || low.startsWith(kl + '(')
                                || low.startsWith(kl + '（')
                                || low.startsWith(kl + '-')) {{
                                return item;
                            }}
                        }}
                    }}
                    return null;
                }};
                let tItems = menuItems();
                let tTarget = findThinking(tItems);
                if (!tTarget) {{
                    if (tItems.length === 0) {{
                        picker.click();
                        tItems = await waitMenuItems();
                    }}
                    tTarget = findThinking(tItems);
                }}
                if (tTarget) {{
                    tTarget.click();
                    await sleep(35);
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

struct TempPromptFileGuard {
    path: PathBuf,
}

impl TempPromptFileGuard {
    fn create_in(dir: &std::path::Path, prompt: &str) -> std::io::Result<Self> {
        let path = dir.join(format!("gemini_prompt_{}.txt", Uuid::new_v4().simple()));
        let guard = Self { path };
        std::fs::write(&guard.path, prompt)?;
        Ok(guard)
    }

    fn create(prompt: &str) -> std::io::Result<Self> {
        Self::create_in(&std::env::temp_dir(), prompt)
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempPromptFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn evaluate_attachment_readiness_response(
    val: &Value,
    expected_count: usize,
) -> Result<(), BridgeError> {
    if let Some(err_msg) = val
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Err(BridgeError::CaptureFailed(format!(
            "页面拒绝或上传附件失败：{err_msg}"
        )));
    }
    let ready = val.get("ready").and_then(Value::as_bool).unwrap_or(false);
    let loading = val.get("loading").and_then(Value::as_u64).unwrap_or(0);
    let actual_count = val
        .get("chips")
        .or_else(|| val.get("count"))
        .and_then(Value::as_u64);

    if !ready || loading > 0 {
        return Err(BridgeError::CaptureFailed(format!(
            "附件上传未全部就绪（预期 {} 个，实际就绪 {:?} 个，上传中 {} 个）",
            expected_count, actual_count, loading
        )));
    }
    match actual_count {
        Some(c) if c >= expected_count as u64 => Ok(()),
        other => Err(BridgeError::CaptureFailed(format!(
            "附件预览数量不足（预期 {} 个，实际确认 {:?} 个），已中止发送防止遗漏附件",
            expected_count, other
        ))),
    }
}

async fn upload_files_to_composer(tab: &CdpTab, files: &[PathBuf]) -> Result<(), BridgeError> {
    if files.is_empty() {
        return Ok(());
    }
    let selector = "input[type=\"file\"]";
    if tab.set_file_inputs(selector, files).await.is_err() {
        let _ = tab
            .eval_json(
                r#"(async () => {
                    const sleep = ms => new Promise(r => setTimeout(r, ms));
                    const triggers = [
                        'button[data-test-id*="upload"]',
                        'button[aria-label*="Upload"]',
                        'button[aria-label*="上传"]',
                        'button[aria-label*="Add file"]',
                        'button[aria-label*="添加文件"]',
                        'button[mattooltip*="Upload"]',
                        'button[mattooltip*="上传"]'
                    ];
                    for (const s of triggers) {
                        const btn = document.querySelector(s);
                        if (btn && btn.offsetParent !== null) {
                            btn.click();
                            await sleep(180);
                            if (document.querySelector('input[type="file"]')) return true;
                        }
                    }
                    return Boolean(document.querySelector('input[type="file"]'));
                })()"#,
            )
            .await;
        tab.set_file_inputs(selector, files).await?;
        let _ = tab
            .eval_json(
                r#"(() => {
                    document.querySelectorAll('.cdk-overlay-backdrop.cdk-overlay-backdrop-showing').forEach(b => b.click());
                    return true;
                })()"#,
            )
            .await;
    }

    let expected_count = files.len();
    let wait_script = format!(
        r#"(async () => {{
            const sleep = ms => new Promise(r => setTimeout(r, ms));
            const expected = {expected_count};
            const removeBtnSel = 'button[aria-label*="Remove"], button[aria-label*="移除"], button[aria-label*="删除"]';
            const previewSel = 'uploader-file-preview, .file-preview, [data-test-id*="file-preview"], [data-test-id*="image-preview"], [data-test-id*="file"]';
            const loadingSel = 'mat-progress-spinner, [role="progressbar"], .upload-spinner, [aria-label*="Uploading"], [aria-label*="正在上传"]';
            const countChips = () => {{
                const removeBtns = document.querySelectorAll(removeBtnSel).length;
                if (removeBtns > 0) return removeBtns;
                return document.querySelectorAll(previewSel).length;
            }};
            const detectUploadError = () => {{
                const alerts = document.querySelectorAll('[role="alert"], mat-snack-bar-container, .error-message');
                for (const el of alerts) {{
                    const t = (el.innerText || el.textContent || '').trim();
                    if (!t) continue;
                    const lower = t.toLowerCase();
                    if (lower.includes('upload') || lower.includes('unsupported') || lower.includes('too large') || lower.includes('failed') || t.includes('上传失败') || t.includes('不支持') || t.includes('过大')) {{
                        return t.slice(0, 160);
                    }}
                }}
                return '';
            }};
            for (let i = 0; i < 60; i++) {{
                await sleep(100);
                const err = detectUploadError();
                if (err) return {{ ready: false, chips: countChips(), count: countChips(), expected, loading: document.querySelectorAll(loadingSel).length, error: err }};
                const chips = countChips();
                const loading = document.querySelectorAll(loadingSel).length;
                if (chips >= expected && loading === 0) {{
                    return {{ ready: true, chips, count: chips, expected, loading: 0, error: '' }};
                }}
            }}
            const finalChips = countChips();
            const finalLoading = document.querySelectorAll(loadingSel).length;
            return {{ ready: false, chips: finalChips, count: finalChips, expected, loading: finalLoading, error: '' }};
        }})()"#
    );
    let readiness = tab.eval_json(&wait_script).await.map_err(|e| {
        BridgeError::CaptureFailed(format!("校验附件上传就绪状态失败：{e}"))
    })?;
    evaluate_attachment_readiness_response(&readiness, expected_count)?;
    Ok(())
}

const SUBMIT_JS_HELPERS: &str = r#"
        const editorSel = 'div.ql-editor[contenteditable="true"], rich-textarea [contenteditable="true"], [role="textbox"][contenteditable="true"], textarea';
        const attChipSel = 'button[aria-label*="Remove"], button[aria-label*="移除"], button[aria-label*="删除"], uploader-file-preview, .file-preview, [data-test-id*="image-preview"]';
        const isVisible = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
        const isEnabled = (btn) => Boolean(btn && isVisible(btn) && !btn.disabled && btn.getAttribute('aria-disabled') !== 'true');
        const getEditor = () => document.querySelector(editorSel);
        const readEditorText = (el) => {
            if (!el || !isVisible(el)) return '';
            return (el.tagName === 'TEXTAREA' ? el.value : (el.innerText || el.textContent || '')).trim();
        };
        const countPendingAttachmentChips = () => {
            let n = 0;
            document.querySelectorAll(attChipSel).forEach((el) => {
                if (isVisible(el)) n++;
            });
            return n;
        };
        const isStopControl = (el) => {
            if (!el) return false;
            const btn = (el.closest && el.closest('button, [role="button"], a')) || el;
            if (btn.classList && (btn.classList.contains('stop-button') || (btn.classList.contains('send-button') && btn.classList.contains('stop')))) return true;
            const attrs = [
                btn.getAttribute && btn.getAttribute('aria-label'),
                btn.getAttribute && btn.getAttribute('mattooltip'),
                btn.getAttribute && btn.getAttribute('title'),
                btn.getAttribute && btn.getAttribute('data-test-id'),
                btn.getAttribute && btn.getAttribute('fonticon'),
                btn.getAttribute && btn.getAttribute('data-mat-icon-name')
            ].filter(Boolean).join(' ').toLowerCase();
            if (/\bstop\b/.test(attrs) || attrs.includes('停止') || attrs.includes('中止')) return true;
            const txt = ((btn.innerText || btn.textContent || '') + '').replace(/\s+/g, ' ').trim().toLowerCase();
            if (txt === 'stop' || txt === '停止' || txt === '中止' || /\bstop\b/.test(txt) || txt.includes('停止')) return true;
            const icon = btn.querySelector && btn.querySelector('mat-icon, .mat-icon, svg');
            if (icon) {
                const iconAttrs = [icon.getAttribute('fonticon'), icon.getAttribute('data-mat-icon-name'), icon.getAttribute('aria-label')].filter(Boolean).join(' ').toLowerCase();
                const iconTxt = (icon.textContent || '').trim().toLowerCase();
                if (/\bstop\b/.test(iconAttrs) || iconAttrs.includes('停止') || iconTxt === 'stop' || iconTxt.includes('停止')) return true;
            }
            return false;
        };
        const hasVisibleStop = () => {
            const direct = document.querySelectorAll('button[aria-label*="stop" i], button[aria-label*="停止"], button.stop-button, button.send-button.stop, button[data-test-id*="stop" i], button[mattooltip*="stop" i], button[mattooltip*="停止"], mat-icon[fonticon="stop"], mat-icon[data-mat-icon-name="stop"]');
            for (const el of direct) {
                if (isVisible(el)) return true;
            }
            const btns = document.querySelectorAll('button, [role="button"]');
            for (const btn of btns) {
                if (isVisible(btn) && isStopControl(btn)) return true;
            }
            return false;
        };
        const hasThinkingOrBusy = () => {
            const nodes = document.querySelectorAll(
                'model-response mat-progress-spinner, model-response [aria-busy="true"], .thinking-indicator, .processing-state-agent-working-header, .state-header.status-container'
            );
            for (const n of nodes) {
                if (isVisible(n)) return true;
            }
            return false;
        };
        const readUserQueries = () => {
            let nodes = Array.from(document.querySelectorAll('user-query'));
            if (nodes.length === 0) {
                nodes = Array.from(document.querySelectorAll('[data-message-author-role="user"]'));
            }
            if (nodes.length === 0) {
                nodes = Array.from(document.querySelectorAll('user-query-content'));
            }
            let latestText = '';
            if (nodes.length > 0) {
                const last = nodes[nodes.length - 1];
                latestText = ((last.innerText || last.textContent || '') + '').replace(/\s+/g, ' ').trim().slice(0, 160);
            }
            return { count: nodes.length, latestText };
        };
        const countModelResponses = () => {
            return document.querySelectorAll('model-response, [data-message-author-role="model"]').length;
        };
        const findSendButton = (editor) => {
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
            for (const s of selectors) {
                try {
                    const btn = document.querySelector(s);
                    if (isEnabled(btn) && !isStopControl(btn)) return btn;
                } catch (_) {}
            }
            const box = editor && (editor.closest('input-container, .input-area-container, form, .text-input-field') || editor.parentElement?.parentElement?.parentElement);
            if (box) {
                const btns = Array.from(box.querySelectorAll('button, [role="button"]')).filter(b => isEnabled(b) && !isStopControl(b));
                if (btns.length > 0) {
                    btns.sort((a, b) => b.getBoundingClientRect().right - a.getBoundingClientRect().right);
                    return btns[0];
                }
            }
            return null;
        };
"#;

const SUBMIT_CLICK_JS_TEMPLATE: &str = r#"(() => {
/*__SUBMIT_HELPERS__*/
    if (hasVisibleStop()) return { clicked: false, stopVisible: true, editorEmpty: false };
    const editor = getEditor();
    if (editor && isVisible(editor) && readEditorText(editor).length === 0) {
        return { clicked: false, stopVisible: false, editorEmpty: true };
    }
    const target = findSendButton(editor);
    if (!target) return { clicked: false, stopVisible: hasVisibleStop(), editorEmpty: false };
    if (isStopControl(target)) return { clicked: false, stopVisible: true, editorEmpty: false };
    const rect = target.getBoundingClientRect();
    target.click();
    return {
        clicked: true,
        stopVisible: false,
        editorEmpty: false,
        x: rect.left + rect.width / 2,
        y: rect.top + rect.height / 2,
        w: rect.width,
        h: rect.height
    };
})()"#;

const SUBMIT_STATE_JS_TEMPLATE: &str = r#"(() => {
/*__SUBMIT_HELPERS__*/
    const editor = getEditor();
    const present = Boolean(editor && isVisible(editor));
    const txt = present ? readEditorText(editor) : '';
    const stopVisible = hasVisibleStop();
    const thinkingOrBusy = hasThinkingOrBusy();
    const pendingAttachmentChips = countPendingAttachmentChips();
    const userQueries = readUserQueries();
    const modelResponseCount = countModelResponses();
    let sx = 0, sy = 0, sw = 0, sh = 0;
    let sendButtonAvailable = false;
    if (!stopVisible) {
        const target = findSendButton(editor);
        if (target) {
            const r = target.getBoundingClientRect();
            sx = r.left + r.width / 2;
            sy = r.top + r.height / 2;
            sw = r.width;
            sh = r.height;
            sendButtonAvailable = sw > 2 && sh > 2;
        }
    }
    return {
        editorPresent: present,
        editorEmpty: present && txt.length === 0,
        hasText: txt.length > 0,
        pendingAttachmentChips,
        stopVisible,
        thinkingOrBusy,
        userQueryCount: userQueries.count,
        latestUserQueryText: userQueries.latestText,
        modelResponseCount,
        sendButtonAvailable,
        sendX: sx,
        sendY: sy,
        sendW: sw,
        sendH: sh
    };
})()"#;

fn build_submit_click_script() -> String {
    SUBMIT_CLICK_JS_TEMPLATE.replace("/*__SUBMIT_HELPERS__*/", SUBMIT_JS_HELPERS)
}

fn build_submit_state_script() -> String {
    SUBMIT_STATE_JS_TEMPLATE.replace("/*__SUBMIT_HELPERS__*/", SUBMIT_JS_HELPERS)
}

#[derive(Debug, Default)]
struct SubmitUiProbe {
    snapshot: SendDomVerificationSnapshot,
    send_x: f64,
    send_y: f64,
    send_w: f64,
    send_h: f64,
}

async fn probe_submit_ui(tab: &CdpTab, state_script: &str) -> Option<SubmitUiProbe> {
    let v = tab.eval_json(state_script).await.ok()?;
    let send_w = v.get("sendW").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let send_h = v.get("sendH").and_then(|x| x.as_f64()).unwrap_or(0.0);
    Some(SubmitUiProbe {
        snapshot: SendDomVerificationSnapshot {
            editor_present: v
                .get("editorPresent")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            editor_empty: v
                .get("editorEmpty")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            has_text: v.get("hasText").and_then(|x| x.as_bool()).unwrap_or(false),
            pending_attachment_chips: v
                .get("pendingAttachmentChips")
                .and_then(|x| x.as_u64())
                .unwrap_or(0) as usize,
            stop_visible: v
                .get("stopVisible")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            thinking_or_busy: v
                .get("thinkingOrBusy")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            user_query_count: v
                .get("userQueryCount")
                .and_then(|x| x.as_u64())
                .unwrap_or(0) as usize,
            model_response_count: v
                .get("modelResponseCount")
                .and_then(|x| x.as_u64())
                .unwrap_or(0) as usize,
            latest_user_query_text: v
                .get("latestUserQueryText")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            send_button_available: v
                .get("sendButtonAvailable")
                .and_then(|x| x.as_bool())
                .unwrap_or(send_w > 2.0 && send_h > 2.0),
        },
        send_x: v.get("sendX").and_then(|x| x.as_f64()).unwrap_or(0.0),
        send_y: v.get("sendY").and_then(|x| x.as_f64()).unwrap_or(0.0),
        send_w,
        send_h,
    })
}

async fn wait_for_send_confirmation(
    tab: &CdpTab,
    state_script: &str,
    sm: &mut SendStateMachine,
    window_ms: u64,
) -> Option<SendConfirmEvidence> {
    let started = Instant::now();
    loop {
        if let Some(probe) = probe_submit_ui(tab, state_script).await {
            if let Some(evidence) = sm.observe_confirmation_probe(&probe.snapshot) {
                return Some(evidence);
            }
        }
        if started.elapsed() >= Duration::from_millis(window_ms) {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

/// Perform mandatory multi-sample triple DOM verification when `SendState` enters `MaybeSent`:
/// 1. New user message appeared (`user_query_count` / `latest_user_query_text`)
/// 2. Active generation state (`stop_visible` / `thinking_or_busy` / `model_response_count`)
/// 3. Composer & attachment clear state (`editor_present` / `editor_empty` / `pending_attachment_chips`)
/// Immediately locks `ConfirmedSent` if ANY sample observes positive evidence; only unlocks
/// `ConfirmedNotSent` when ALL consecutive samples prove the unsent text is still sitting in an
/// idle composer with zero signs of user message or generation.
async fn run_triple_dom_verification(
    tab: &CdpTab,
    state_script: &str,
    sm: &mut SendStateMachine,
) -> (MaybeSentVerdict, Option<SubmitUiProbe>) {
    let mut consecutive_not_sent = 0usize;
    let mut saw_ambiguous = false;
    let mut last_probe: Option<SubmitUiProbe> = None;

    for sample_idx in 0..TRIPLE_DOM_VERIFY_SAMPLES {
        let probe = probe_submit_ui(tab, state_script).await;
        let verdict =
            evaluate_triple_dom_verification(sm.baseline(), probe.as_ref().map(|p| &p.snapshot));
        match verdict {
            MaybeSentVerdict::ConfirmedSent(_) => {
                let applied =
                    sm.apply_triple_dom_verification(probe.as_ref().map(|p| &p.snapshot));
                return (applied, probe);
            }
            MaybeSentVerdict::ConfirmedNotSent => {
                consecutive_not_sent += 1;
                last_probe = probe;
            }
            MaybeSentVerdict::StillAmbiguous { .. } => {
                saw_ambiguous = true;
                consecutive_not_sent = 0;
                last_probe = probe;
            }
        }
        if sample_idx + 1 < TRIPLE_DOM_VERIFY_SAMPLES {
            tokio::time::sleep(Duration::from_millis(TRIPLE_DOM_VERIFY_INTERVAL_MS)).await;
        }
    }

    if !saw_ambiguous && consecutive_not_sent == TRIPLE_DOM_VERIFY_SAMPLES {
        let applied = sm.apply_triple_dom_verification(last_probe.as_ref().map(|p| &p.snapshot));
        (applied, last_probe)
    } else {
        let applied = sm.apply_triple_dom_verification(None);
        (applied, last_probe)
    }
}

async fn submit_prompt(
    tab: &CdpTab,
    prompt: &str,
    attachments: &[PathBuf],
    txt_upload_threshold: usize,
    out_send_state: &mut SendState,
    slot_guard: Option<&TabSlotCheckoutGuard>,
) -> Result<SendConfirmEvidence, BridgeError> {
    let mut sm = SendStateMachine::new(SendDomBaseline::default());
    *out_send_state = sm.state().clone();

    let mut _temp_file_guard: Option<TempPromptFileGuard> = None;
    let mut text_to_type = prompt.to_string();
    let mut files_to_upload: Vec<PathBuf> = attachments.to_vec();

    // Large-prompt fallback: upload as a `.txt` file attachment via CDP `DOM.setFileInputFiles`.
    // The RAII guard guarantees the temporary plaintext file is removed even when `submit_prompt`
    // is cancelled/dropped mid-flight by `tokio::select!` or returns early with `?`.
    let mut large_txt_path: Option<PathBuf> = None;
    if txt_upload_threshold > 0 && prompt.len() > txt_upload_threshold {
        if let Ok(guard) = TempPromptFileGuard::create(prompt) {
            large_txt_path = Some(guard.path().to_path_buf());
            _temp_file_guard = Some(guard);
        }
    }

    if let Some(ref txt_path) = large_txt_path {
        let mut combined = files_to_upload.clone();
        combined.push(txt_path.clone());
        match upload_files_to_composer(tab, &combined).await {
            Ok(()) => {
                debug!(
                    "Uploaded {} multimodal attachment(s) + large prompt ({} bytes) as TXT attachment",
                    files_to_upload.len(),
                    prompt.len()
                );
                text_to_type = "Please read the attached files and prompt completely and follow all instructions inside them.".to_string();
                files_to_upload.clear();
            }
            Err(err) => {
                if !files_to_upload.is_empty() {
                    if let Err(e) = upload_files_to_composer(tab, &files_to_upload).await {
                        let msg = format!(
                            "上传多模态附件到 Gemini Web 失败：{e}（合传失败原因：{err}）"
                        );
                        sm.mark_pre_send_failed(msg.clone());
                        *out_send_state = sm.into_state();
                        return Err(BridgeError::CaptureFailed(msg));
                    }
                    files_to_upload.clear();
                }
            }
        }
    }

    if !files_to_upload.is_empty() {
        if let Err(e) = upload_files_to_composer(tab, &files_to_upload).await {
            let msg = format!("上传多模态附件到 Gemini Web 失败：{e}");
            sm.mark_pre_send_failed(msg.clone());
            *out_send_state = sm.into_state();
            return Err(BridgeError::CaptureFailed(msg));
        }
        debug!(
            "Uploaded {} multimodal attachment(s) to Gemini Web composer",
            files_to_upload.len()
        );
    }

    if text_to_type.trim().is_empty() && !attachments.is_empty() {
        text_to_type = "请查看并分析已上传的附件内容。".to_string();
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

    let focused = match tab.eval_json(focus_script).await {
        Ok(val) => val.as_bool().unwrap_or(false),
        Err(err) => {
            sm.mark_pre_send_failed(format!("Composer focus eval failed: {err}"));
            *out_send_state = sm.into_state();
            return Err(err);
        }
    };
    if !focused {
        let msg = "Could not focus Gemini Web composer input".to_string();
        sm.mark_pre_send_failed(msg.clone());
        *out_send_state = sm.into_state();
        return Err(BridgeError::CaptureFailed(msg));
    }

    if let Err(err) = tab.insert_text(&text_to_type).await {
        sm.mark_pre_send_failed(format!("Composer insert_text failed: {err}"));
        *out_send_state = sm.into_state();
        return Err(err);
    }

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

    let had_uploaded_files = !attachments.is_empty() || large_txt_path.is_some();
    let click_script = build_submit_click_script();
    let state_script = build_submit_state_script();

    // Capture pre-send DOM baseline and refuse empty composer or already-generating tabs before
    // any send trigger is ever fired (`PreSendFailed`).
    if let Some(st) = probe_submit_ui(tab, &state_script).await {
        if st.snapshot.editor_empty {
            let msg = "Gemini Web composer is empty before submit_prompt".to_string();
            sm.mark_pre_send_failed(msg.clone());
            *out_send_state = sm.into_state();
            return Err(BridgeError::CaptureFailed(msg));
        }
        if st.snapshot.stop_visible {
            let msg =
                "Gemini Web tab is already generating (Stop button visible) before submit_prompt"
                    .to_string();
            sm.mark_pre_send_failed(msg.clone());
            *out_send_state = sm.into_state();
            return Err(BridgeError::CaptureFailed(msg));
        }
        sm.set_baseline(SendDomBaseline {
            user_query_count: st.snapshot.user_query_count,
            model_response_count: st.snapshot.model_response_count,
            had_attachments: had_uploaded_files,
            last_user_query_text: st.snapshot.latest_user_query_text,
            prompt_snippet: normalize_dom_probe_text(&text_to_type, 48),
        });
    } else {
        sm.set_baseline(SendDomBaseline {
            had_attachments: had_uploaded_files,
            prompt_snippet: normalize_dom_probe_text(&text_to_type, 48),
            ..SendDomBaseline::default()
        });
    }
    let _ = sm.mark_ready();
    *out_send_state = sm.state().clone();

    // Step 1: Primary DOM send button click (strictly excluding Stop/停止 controls), polled in
    // Rust so background-tab JS timer throttling cannot shorten the 1.25s confirmation window.
    let mut click_info = Value::Null;
    for _ in 0..8 {
        click_info = tab.eval_json(&click_script).await.unwrap_or(Value::Null);
        if click_info
            .get("clicked")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || click_info
                .get("editorEmpty")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            || click_info
                .get("stopVisible")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let dom_clicked = click_info
        .get("clicked")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let stop_visible_before_click = click_info
        .get("stopVisible")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let editor_empty_before_click = click_info
        .get("editorEmpty")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if dom_clicked {
        if let Some(g) = slot_guard {
            g.mark_submitted();
        }
        let _ = sm.begin_dispatch(SendDispatchMethod::DomClick);
        *out_send_state = sm.state().clone();

        if let Some(evidence) =
            wait_for_send_confirmation(tab, &state_script, &mut sm, SUBMIT_COMPOSER_CLEAR_WINDOW_MS)
                .await
        {
            *out_send_state = sm.into_state();
            return Ok(evidence);
        }

        sm.mark_confirmation_failed("Send confirmation window expired after DOM click");
        *out_send_state = sm.state().clone();
        warn!(
            "submit_prompt: DOM click on tab {} entered SendState::MaybeSent; running triple DOM verification before any fallback",
            tab.target_id
        );

        let (verdict, _) = run_triple_dom_verification(tab, &state_script, &mut sm).await;
        match verdict {
            MaybeSentVerdict::ConfirmedSent(evidence) => {
                info!(
                    "submit_prompt: triple DOM verification resolved MaybeSent -> ConfirmedSent({:?}) on tab {} (attempts={}, checks={}); skipping resend",
                    evidence,
                    tab.target_id,
                    sm.dispatch_attempts(),
                    sm.triple_dom_checks()
                );
                *out_send_state = sm.into_state();
                return Ok(evidence);
            }
            MaybeSentVerdict::StillAmbiguous { reason } => {
                let attempts = sm.dispatch_attempts();
                let checks = sm.triple_dom_checks();
                *out_send_state = sm.into_state();
                return Err(BridgeError::CaptureFailed(format!(
                    "Gemini Web prompt submission uncertain (MaybeSent after DOM click: {reason}; attempts={attempts}, checks={checks}); blind resend suppressed"
                )));
            }
            MaybeSentVerdict::ConfirmedNotSent => {
                debug!(
                    "submit_prompt: triple DOM verification confirmed DOM click did not submit on tab {}; permitting guarded fallback",
                    tab.target_id
                );
            }
        }
    } else if stop_visible_before_click {
        let msg = "Stop control became visible before send button click on Gemini Web".to_string();
        sm.mark_pre_send_failed(msg.clone());
        *out_send_state = sm.into_state();
        return Err(BridgeError::CaptureFailed(msg));
    } else if editor_empty_before_click {
        let msg = "Composer became empty before send button click on Gemini Web".to_string();
        sm.mark_pre_send_failed(msg.clone());
        *out_send_state = sm.into_state();
        return Err(BridgeError::CaptureFailed(msg));
    }

    // Step 2: Guarded Fallback 1 — trusted native CDP mouse click ONLY when SendState is
    // `ReadyToSend` (either send button was not clicked yet or triple DOM verification proved
    // `ConfirmedNotSent`) and a fresh probe shows unsent text, no Stop/busy state, and an enabled
    // non-Stop send button.
    if sm.state().allows_guarded_dispatch() {
        if let Some(st) = probe_submit_ui(tab, &state_script).await {
            if sm.has_dispatched() {
                if let MaybeSentVerdict::ConfirmedSent(evidence) =
                    evaluate_triple_dom_verification(sm.baseline(), Some(&st.snapshot))
                {
                    let _ = sm.apply_triple_dom_verification(Some(&st.snapshot));
                    *out_send_state = sm.into_state();
                    return Ok(evidence);
                }
            }
            if !st.snapshot.stop_visible
                && !st.snapshot.thinking_or_busy
                && st.snapshot.has_text
                && st.snapshot.send_button_available
                && st.send_w > 2.0
                && st.send_h > 2.0
            {
                if let Some(g) = slot_guard {
                    g.mark_submitted();
                }
                let _ = sm.begin_dispatch(SendDispatchMethod::CdpClick);
                *out_send_state = sm.state().clone();

                let click_err = tab.click_point(st.send_x, st.send_y).await.err();
                if let Some(evidence) = wait_for_send_confirmation(
                    tab,
                    &state_script,
                    &mut sm,
                    SUBMIT_COMPOSER_CLEAR_WINDOW_MS,
                )
                .await
                {
                    *out_send_state = sm.into_state();
                    return Ok(evidence);
                }

                let fail_reason = match click_err {
                    Some(e) => format!("CDP click error ({e}) and no confirmation"),
                    None => "Send confirmation window expired after CDP click".to_string(),
                };
                sm.mark_confirmation_failed(fail_reason);
                *out_send_state = sm.state().clone();
                warn!(
                    "submit_prompt: CDP click on tab {} entered SendState::MaybeSent; running triple DOM verification",
                    tab.target_id
                );

                let (verdict, _) = run_triple_dom_verification(tab, &state_script, &mut sm).await;
                match verdict {
                    MaybeSentVerdict::ConfirmedSent(evidence) => {
                        info!(
                            "submit_prompt: triple DOM verification resolved MaybeSent -> ConfirmedSent({:?}) after CDP click on tab {}",
                            evidence, tab.target_id
                        );
                        *out_send_state = sm.into_state();
                        return Ok(evidence);
                    }
                    MaybeSentVerdict::StillAmbiguous { reason } => {
                        *out_send_state = sm.into_state();
                        return Err(BridgeError::CaptureFailed(format!(
                            "Gemini Web prompt submission uncertain (MaybeSent after CDP click: {reason}); blind resend suppressed"
                        )));
                    }
                    MaybeSentVerdict::ConfirmedNotSent => {
                        debug!(
                            "submit_prompt: triple DOM verification confirmed CDP click did not submit on tab {}",
                            tab.target_id
                        );
                    }
                }
            }
        }
    }

    // Step 3: Guarded Fallback 2 — trusted native CDP Enter ONLY when SendState is `ReadyToSend`,
    // composer is mounted with unsent text, and fresh pre-Enter re-probe confirms no Stop/busy
    // control and no new user/model turn appeared.
    if sm.state().allows_guarded_dispatch() {
        if let Some(st) = probe_submit_ui(tab, &state_script).await {
            if st.snapshot.editor_present
                && st.snapshot.has_text
                && !st.snapshot.stop_visible
                && !st.snapshot.thinking_or_busy
            {
                let _ = tab.eval_json(focus_script_keep_text()).await;
                let still_safe = probe_submit_ui(tab, &state_script)
                    .await
                    .map(|fresh| {
                        matches!(
                            evaluate_triple_dom_verification(sm.baseline(), Some(&fresh.snapshot)),
                            MaybeSentVerdict::ConfirmedNotSent
                        )
                    })
                    .unwrap_or(false);
                if still_safe {
                    if let Some(g) = slot_guard {
                        g.mark_submitted();
                    }
                    let _ = sm.begin_dispatch(SendDispatchMethod::EnterKey);
                    *out_send_state = sm.state().clone();

                    let enter_err = tab.press_enter().await.err();
                    if let Some(evidence) = wait_for_send_confirmation(
                        tab,
                        &state_script,
                        &mut sm,
                        SUBMIT_COMPOSER_CLEAR_WINDOW_MS,
                    )
                    .await
                    {
                        *out_send_state = sm.into_state();
                        return Ok(evidence);
                    }

                    let fail_reason = match enter_err {
                        Some(e) => format!("CDP Enter error ({e}) and no confirmation"),
                        None => "Send confirmation window expired after Enter fallback".to_string(),
                    };
                    sm.mark_confirmation_failed(fail_reason);
                    *out_send_state = sm.state().clone();

                    let (verdict, _) =
                        run_triple_dom_verification(tab, &state_script, &mut sm).await;
                    if let MaybeSentVerdict::ConfirmedSent(evidence) = verdict {
                        info!(
                            "submit_prompt: triple DOM verification resolved MaybeSent -> ConfirmedSent({:?}) after Enter fallback on tab {}",
                            evidence, tab.target_id
                        );
                        *out_send_state = sm.into_state();
                        return Ok(evidence);
                    }
                }
            }
        }
    }

    let final_msg = if sm.has_dispatched() {
        let reason =
            "Prompt send triggers did not confirm submission after triple DOM verification"
                .to_string();
        // Because `dispatch_attempts > 0`, `mark_pre_send_failed` structurally locks `MaybeSent`
        // and refuses to downgrade to `PreSendFailed`.
        sm.mark_pre_send_failed(reason.clone());
        format!(
            "Could not confirm prompt submission on Gemini Web (SendState=MaybeSent: {reason})"
        )
    } else {
        let reason =
            "Could not trigger prompt submission on Gemini Web before dispatch (send button unavailable)"
                .to_string();
        sm.mark_pre_send_failed(reason.clone());
        reason
    };
    *out_send_state = sm.into_state();
    Err(BridgeError::CaptureFailed(final_msg))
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
    let _ = stop_generation_reliable(tab).await;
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

/// Optional leading apology/interjection prefixes that Gemini Web may prepend to a generic
/// fallback error reply (normalized: lowercase, punctuation stripped, whitespace collapsed).
const GENERIC_FALLBACK_LEADING_APOLOGIES: &[&str] = &[
    "im sorry",
    "i am sorry",
    "sorry",
    "oops",
    "很抱歉",
    "抱歉",
    "对不起",
    "對不起",
];

/// Anchored core generic fallback error stems (must appear at the start of the normalized reply
/// after optional leading apology, and any trailing text must consist strictly of allowed fallback
/// retry/inability/error-code clauses).
const GENERIC_FALLBACK_ERROR_STEMS: &[&str] = &[
    // English stems
    "i encountered an error doing what you asked",
    "i encountered an error",
    "something went wrong",
    "there was an error generating a response",
    "there was an error generating",
    "there was an error processing your request",
    "there was an error",
    "an error occurred while generating",
    "an error occurred while processing your request",
    "an error occurred",
    "error generating a response",
    "error generating response",
    "unable to generate a response",
    "failed to generate a response",
    // Simplified & Traditional Chinese: code limitation / refusal fallback stems
    "由于程序代码的局限",
    "由於程式碼的侷限",
    "由於程式碼的局限",
    "由於程式碼的限制",
    "程序代码的局限",
    "程式碼的侷限",
    // Simplified & Traditional Chinese: common Gemini Web generic fallback error stems
    "出错了",
    "出錯了",
    "出了点问题",
    "出了點問題",
    "出了些问题",
    "出了些問題",
    "出现错误",
    "出現錯誤",
    "出现了错误",
    "出現了錯誤",
    "发生错误",
    "發生錯誤",
    "发生了错误",
    "發生了錯誤",
    "生成回复时出错",
    "生成回复时发生错误",
    "生成内容时出错",
    "生成内容时发生错误",
    "生成回覆時出錯",
    "生成回覆時發生錯誤",
    "生成內容時出錯",
    "生成內容時發生錯誤",
    "处理您的请求时出错",
    "处理你的请求时出错",
    "处理您的请求时发生错误",
    "处理你的请求时发生错误",
    "處理您的請求時出錯",
    "處理你的請求時出錯",
    "處理您的請求時發生錯誤",
    "處理你的請求時發生錯誤",
    "系统出错了",
    "系统出错",
    "系统出现错误",
    "系统发生错误",
    "系統出錯了",
    "系統出錯",
    "系統出現錯誤",
    "系統發生錯誤",
    "无法生成回复",
    "无法生成内容",
    "無法生成回覆",
    "無法生成內容",
];

/// Strictly allowed short trailing clauses after a generic error stem (retry prompt, inability
/// notice, or short error code). Any other trailing prose (e.g. technical explanations or line
/// numbers) rejects the match so normal replies are never falsely intercepted.
const GENERIC_FALLBACK_ALLOWED_TAIL_CLAUSES: &[&str] = &[
    // English retry / inability / error-code clauses
    "doing what you asked",
    "while generating a response",
    "while generating response",
    "while generating",
    "while processing your request",
    "while processing the request",
    "generating a response",
    "generating response",
    "a response",
    "please try again later",
    "please try again",
    "try again later",
    "try again",
    "please refresh",
    "please reload",
    "please wait",
    "error code",
    "code",
    "status",
    // Simplified & Traditional Chinese retry / inability clauses
    "请稍后重试",
    "请稍后再试",
    "请稍等重试",
    "请重试",
    "请再试一次",
    "请再试",
    "请刷新重试",
    "请刷新页面",
    "请刷新",
    "請稍後重試",
    "請稍後再試",
    "請重試",
    "請再試一次",
    "請再試",
    "請刷新頁面",
    "无法生成内容",
    "无法生成回复",
    "无法完成该请求",
    "无法完成你的请求",
    "无法完成您的请求",
    "无法完成请求",
    "无法完成",
    "无法继续完成该请求",
    "无法继续完成",
    "我无法继续完成该请求",
    "我无法完成该请求",
    "我无法完成你的请求",
    "我无法完成您的请求",
    "我无法处理该请求",
    "无法处理该请求",
    "无法处理你的请求",
    "无法处理您的请求",
    "無法生成內容",
    "無法生成回覆",
    "無法完成該請求",
    "無法完成您的請求",
    "無法完成",
    "無法繼續完成該請求",
    "無法繼續完成",
    "我無法繼續完成該請求",
    "我無法完成該請求",
    "暂时无法处理",
    "暫時無法處理",
];

fn normalize_generic_error_probe(text: &str) -> String {
    let mut out = String::new();
    let mut last_space = true;
    for ch in text.trim().chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_space = false;
        }
    }
    out.trim().to_string()
}

fn strip_anchored_phrase<'a>(text: &'a str, phrase: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(phrase)?;
    if rest.is_empty() {
        return Some(rest);
    }
    let phrase_ends_ascii = phrase.chars().last().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_starts_ascii = rest.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
    if phrase_ends_ascii && rest_starts_ascii {
        return None;
    }
    Some(rest.trim_start())
}

fn strip_leading_apology(norm: &str) -> &str {
    for apology in GENERIC_FALLBACK_LEADING_APOLOGIES {
        if let Some(rest) = strip_anchored_phrase(norm, apology) {
            return rest;
        }
    }
    norm
}

fn strip_short_error_code_token(text: &str) -> Option<&str> {
    let token = text.split_whitespace().next()?;
    let chars = token.chars().count();
    if chars == 0 || chars > 8 {
        return None;
    }
    let is_digits = token.chars().all(|c| c.is_ascii_digit());
    let is_err_code = (token.starts_with('e') || token.starts_with("err"))
        && token
            .trim_start_matches("err")
            .trim_start_matches('e')
            .chars()
            .all(|c| c.is_ascii_digit())
        && token.chars().any(|c| c.is_ascii_digit());
    if is_digits || is_err_code {
        Some(text[token.len()..].trim_start())
    } else {
        None
    }
}

fn is_allowed_generic_error_tail(tail: &str) -> bool {
    let mut rem = tail.trim();
    if rem.chars().count() > 64 {
        return false;
    }
    for _ in 0..4 {
        if rem.is_empty() {
            return true;
        }
        let mut matched = false;
        for clause in GENERIC_FALLBACK_ALLOWED_TAIL_CLAUSES {
            if let Some(next) = strip_anchored_phrase(rem, clause) {
                rem = next;
                matched = true;
                break;
            }
        }
        if !matched {
            if let Some(next) = strip_short_error_code_token(rem) {
                rem = next;
                matched = true;
            }
        }
        if !matched {
            return false;
        }
    }
    rem.is_empty()
}

fn is_allowed_generic_error_tail_prefix(tail: &str) -> bool {
    let mut rem = tail.trim();
    if rem.is_empty() {
        return true;
    }
    if rem.chars().count() > 64 {
        return false;
    }
    for _ in 0..4 {
        if rem.is_empty() {
            return true;
        }
        let mut matched = false;
        for clause in GENERIC_FALLBACK_ALLOWED_TAIL_CLAUSES {
            if let Some(next) = strip_anchored_phrase(rem, clause) {
                rem = next;
                matched = true;
                break;
            }
        }
        if !matched {
            if let Some(next) = strip_short_error_code_token(rem) {
                rem = next;
                matched = true;
            }
        }
        if !matched {
            return GENERIC_FALLBACK_ALLOWED_TAIL_CLAUSES
                .iter()
                .any(|c| c.starts_with(rem));
        }
    }
    rem.is_empty()
}

/// Detect Gemini Web generic fallback error short replies before they can be streamed to clients.
/// Uses start-anchored grammar `[apology] + <error stem> + [strict fallback tail]` with a hard
/// length bound (`<= 100` normalized chars) so normal technical prose mentioning or starting with
/// error words is never falsely intercepted.
pub(crate) fn detect_generic_fallback_error(text: &str) -> Option<&'static str> {
    let norm = normalize_generic_error_probe(text);
    let char_len = norm.chars().count();
    if norm.is_empty() || char_len > 100 {
        return None;
    }
    let body = strip_leading_apology(&norm);
    if body.is_empty() {
        return None;
    }
    for &stem in GENERIC_FALLBACK_ERROR_STEMS {
        if let Some(tail) = strip_anchored_phrase(body, stem) {
            if is_allowed_generic_error_tail(tail) {
                return Some(stem);
            }
        }
    }
    None
}

/// True while the current text could still grow into an anchored generic fallback error phrase;
/// such prefixes are held back from SSE until they diverge into normal prose, settle as normal
/// short text, or complete into a confirmed generic fallback error.
pub(crate) fn is_generic_fallback_error_prefix(text: &str) -> bool {
    let norm = normalize_generic_error_probe(text);
    if norm.is_empty() || norm.chars().count() > 80 {
        return false;
    }
    if GENERIC_FALLBACK_LEADING_APOLOGIES
        .iter()
        .any(|a| a.starts_with(&norm))
    {
        return true;
    }
    let body = strip_leading_apology(&norm);
    if body.is_empty() {
        return true;
    }
    if GENERIC_FALLBACK_ERROR_STEMS
        .iter()
        .any(|s| s.starts_with(body))
    {
        return true;
    }
    for &stem in GENERIC_FALLBACK_ERROR_STEMS {
        if let Some(tail) = strip_anchored_phrase(body, stem) {
            if is_allowed_generic_error_tail_prefix(tail) {
                return true;
            }
        }
    }
    false
}

fn preview_fallback_error(text: &str) -> String {
    let trimmed = text.trim();
    let mut out: String = trimmed.chars().take(160).collect();
    if trimmed.chars().count() > 160 {
        out.push_str("...");
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn reset_clean_chat_and_submit_prompt(
    tab: &CdpTab,
    app_url: &str,
    is_gemini_desktop: bool,
    temporary_chat_enabled: bool,
    task_mode_active: bool,
    model: &str,
    effective_thinking: Option<&str>,
    prompt: &str,
    attachments: &[PathBuf],
    txt_upload_threshold: usize,
    deadline: Instant,
    cancel: &mut Option<TurnCancelToken>,
    send_state: &mut SendState,
    slot_guard: Option<&TabSlotCheckoutGuard>,
) -> Result<usize, BridgeError> {
    let spa_cleared = clear_stalled_turn_via_new_chat(tab, app_url, deadline).await?;
    if !spa_cleared {
        wait_for_composer(tab, deadline).await?;
    }
    if temporary_chat_enabled {
        let _ = ensure_temporary_chat(tab, deadline, cancel).await?;
    }
    if task_mode_active {
        let _ = ensure_task_mode(tab, is_gemini_desktop).await;
    }
    let native_thinking = thinking_native_level_for_mode(task_mode_active, effective_thinking);
    let _ = select_model_and_thinking(tab, model, native_thinking).await;
    let _ = apply_thinking_protocol_override(
        tab,
        effective_thinking,
        thinking_protocol_write_allowed(task_mode_active),
    )
    .await;
    let fresh_count = count_model_responses(tab).await.unwrap_or(0);
    submit_prompt(
        tab,
        prompt,
        attachments,
        txt_upload_threshold,
        send_state,
        slot_guard,
    )
    .await?;
    Ok(fresh_count)
}

/// Event-driven DOM MutationObserver streamer & fast-settle completion detector.
/// - Excludes `<model-thoughts>` containers from answer deltas, and optionally streams them
///   separately via `thought_tx` / `thoughts` when `include_thoughts == true`.
/// - Responds to `cancel` (or closed `delta_tx`) immediately, clicking Stop in-page within a
///   bounded budget so SSE client disconnects reclaim concurrency & quota within 2 seconds.
/// - Uses `setTimeout(..., 16)` rather than `requestAnimationFrame` so background tabs never stall.
/// - Settles within ~140ms once the Stop button disappears (down from 1,050-1,400ms fixed polling).
#[allow(clippy::too_many_arguments)]
async fn wait_for_reply_stream(
    tab: &CdpTab,
    prev_reply_count: usize,
    turn_started: Instant,
    deadline: Instant,
    delta_tx: Option<&mpsc::UnboundedSender<String>>,
    thought_tx: Option<&mpsc::UnboundedSender<String>>,
    include_thoughts: bool,
    cancel: &mut Option<TurnCancelToken>,
    stop_confirmed: &mut bool,
    emitted_any: &mut bool,
    account_id: &str,
    model: &str,
    permission_broker: &Arc<PermissionBroker>,
    permission_mode: PermissionMode,
    session_key: Option<&str>,
    stall_timeout_secs: u64,
    allow_stall_recovery: bool,
    resume_in_place_prefix: Option<&str>,
) -> Result<WaitStreamOutcome, BridgeError> {
    let mut saw_generating = false;
    let mut last_text = resume_in_place_prefix.unwrap_or("").to_string();
    let mut emitted_text = resume_in_place_prefix.unwrap_or("").to_string();
    let mut last_thoughts = String::new();
    let mut emitted_thoughts = String::new();
    let mut resumed_in_place = false;
    let resume_in_place_utf16 = resume_in_place_prefix
        .map(|s| s.encode_utf16().count())
        .unwrap_or(0);
    let allow_in_place = resume_in_place_prefix.is_some();
    let mut ttft_ms: Option<u64> = None;
    let mut handled_fingerprints: HashMap<u64, Instant> = HashMap::new();
    let mut turn_audits: Vec<PermissionAuditEntry> = Vec::new();
    let mut progress_tracker = DomProgressTracker::new(stall_timeout_secs, Instant::now());

    loop {
        if Instant::now() >= deadline {
            return Err(BridgeError::Timeout(
                "Timed out waiting for Gemini Web response".into(),
            ));
        }

        if is_turn_cancelled(cancel) || delta_tx.is_some_and(|tx| tx.is_closed()) {
            info!(
                "SSE client disconnected mid-generation; clicking Stop on tab {}",
                tab.target_id
            );
            *stop_confirmed =
                stop_generation_for_cancel(tab, Duration::from_millis(950)).await;
            return Err(BridgeError::Cancelled(
                "SSE client disconnected mid-generation".into(),
            ));
        }

        let last_utf16_len = last_text.encode_utf16().count();
        let last_thought_utf16_len = last_thoughts.encode_utf16().count();
        let settle_ms: u64 = if saw_generating { 140 } else { 240 };

        let step_script = format!(
            r#"(async () => {{
                const prevCount = {prev_reply_count};
                const lastLen = {last_utf16_len};
                const lastThoughtLen = {last_thought_utf16_len};
                const includeThoughts = {include_thoughts};
                const settleMs = {settle_ms};
                const allowInPlace = {allow_in_place};
                const inPlaceBaseLen = {resume_in_place_utf16};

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
                    let hasNew = count > prevCount;
                    let inPlace = false;
                    let text = '';
                    let thoughtText = '';
                    let thoughtLen = 0;
                    let thinkingActive = false;
                    let waitingInput = false;
                    let pendingCard = null;
                    const statusParts = [];

                    const statusNodes = Array.from(document.querySelectorAll('.processing-state-agent-working-header, .state-header.status-container'));
                    for (const st of statusNodes) {{
                        if (!isVis(st)) continue;
                        const stTxt = (st.innerText || st.getAttribute('aria-label') || '').trim();
                        if (stTxt.length > 0) statusParts.push(stTxt);
                        const low = stTxt.toLowerCase();
                        if (stTxt.includes('正在等待你输入') || low.includes('waiting for your input') || low.includes('waiting for input')) {{
                            waitingInput = true;
                        }}
                    }}
                    const statusSig = statusParts.join(' | ');

                    const canInspectLast = (hasNew && count > 0) || (allowInPlace && count === prevCount && count > 0);
                    if (canInspectLast) {{
                        const last = responses[count - 1];
                        const spin = last.querySelector('mat-progress-spinner, [aria-busy="true"], .thinking-indicator');
                        if (spin && spin.offsetParent !== null) thinkingActive = true;

                        const thoughtParts = [];
                        last.querySelectorAll('model-thoughts, .thoughts-container, [data-test-id*="thought"]').forEach(t => {{
                            thoughtLen += (t.textContent || '').length;
                            if (includeThoughts) {{
                                const tc = t.cloneNode(true);
                                tc.querySelectorAll('button, mat-icon, .mat-icon, svg, [role="button"], .thoughts-header, .thought-header').forEach(n => n.remove());
                                const tTxt = (tc.innerText || tc.textContent || '').trim();
                                if (tTxt.length > 0) thoughtParts.push(tTxt);
                            }}
                        }});
                        if (includeThoughts && thoughtParts.length > 0) {{
                            thoughtText = thoughtParts.join('\n').trim();
                        }}

                        pendingCard = inspectPermissionCard(last);

                        const candidates = Array.from(last.querySelectorAll('.markdown, message-content, .model-response-text'))
                            .filter(el => !el.closest('model-thoughts, .thoughts-container, [data-test-id*="thought"], .gem-banner-container'));
                        const hasThoughts = Boolean(last.querySelector('model-thoughts, .thoughts-container, [data-test-id*="thought"]'));
                        const hasBanner = Boolean(last.querySelector('.gem-banner-container'));
                        const body = candidates[0] || ((hasThoughts || hasBanner) ? null : last);

                        if (body) {{
                            const clone = body.cloneNode(true);
                            clone.querySelectorAll(
                                'model-thoughts, .thoughts-container, [data-test-id*="thought"], .gem-banner-container, .processing-state-agent-working-header, .state-header, .code-block-decoration, .header-buttons, [data-test-id="code-block-header"], button[aria-label*="Copy"], .copy-path-button'
                            ).forEach(n => n.remove());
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
                        if (!hasNew && allowInPlace && text.length > inPlaceBaseLen) {{
                            hasNew = true;
                            inPlace = true;
                        }}
                    }} else {{
                        const chatRoot = document.querySelector('chat-window, main') || document.body;
                        chatRoot.querySelectorAll('model-thoughts, .thoughts-container, [data-test-id*="thought"]').forEach(t => {{
                            thoughtLen += (t.textContent || '').length;
                        }});
                        if (waitingInput) {{
                            pendingCard = inspectPermissionCard(chatRoot);
                        }}
                    }}

                    const generating = Boolean((stopBtn && stopBtn.offsetParent !== null) || thinkingActive);
                    const alertText = (!hasNew || !generating) ? readAlerts() : '';
                    return {{ generating, waitingInput, pendingCard, count, hasNew, inPlace, text, thoughtText, thoughtLen, statusSig, alertText }};
                }};

                const snap0 = readSnapshot();
                if (snap0.pendingCard) {{
                    return {{ ...snap0, settled: false }};
                }}
                if (snap0.alertText.length > 0 && !snap0.hasNew) {{
                    return {{ ...snap0, settled: false }};
                }}
                if (snap0.hasNew && ((snap0.text.length > 0 && snap0.text.length !== lastLen) || (includeThoughts && snap0.thoughtText.length > 0 && snap0.thoughtText.length !== lastThoughtLen))) {{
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
                        if (s.pendingCard || (s.hasNew && ((s.text.length > 0 && s.text.length !== lastLen) || (includeThoughts && s.thoughtText.length > 0 && s.thoughtText.length !== lastThoughtLen))) || (s.hasNew && !s.generating && !s.waitingInput && s.text.length > 0)) {{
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

        let state = tokio::select! {
            biased;
            _ = wait_turn_cancelled(cancel) => {
                info!(
                    "SSE client disconnected during DOM wait; clicking Stop on tab {}",
                    tab.target_id
                );
                *stop_confirmed =
                    stop_generation_for_cancel(tab, Duration::from_millis(1200)).await;
                return Err(BridgeError::Cancelled(
                    "SSE client disconnected during DOM wait".into(),
                ));
            }
            eval_res = tab.eval_json(&step_script) => eval_res?,
        };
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
        let in_place = state
            .get("inPlace")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if in_place {
            resumed_in_place = true;
        } else if has_new
            && allow_in_place
            && !resumed_in_place
            && emitted_text == resume_in_place_prefix.unwrap_or("")
        {
            emitted_text.clear();
            last_text.clear();
        }
        let settled = state
            .get("settled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let text = state
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let thought_text = state
            .get("thoughtText")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let resp_count = state
            .get("count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let thought_len = state
            .get("thoughtLen")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let status_sig = state
            .get("statusSig")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let has_pending_card = state.get("pendingCard").is_some_and(|v| v.is_object());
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

        // Stream optional `<model-thoughts>` deltas before answer prose when requested.
        if include_thoughts && has_new && !thought_text.is_empty() {
            if let Some(ttx) = thought_tx {
                if let Some(tdelta) = compute_stream_delta(&emitted_thoughts, &thought_text) {
                    let _ = ttx.send(tdelta);
                    *emitted_any = true;
                    emitted_thoughts = thought_text.clone();
                }
            }
            last_thoughts = thought_text.clone();
        }

        // Intercept Gemini Web generic fallback error short replies ONLY once generation has
        // stopped (`!generating && !waiting_input`), BEFORE any SSE delta is sent. While still
        // generating, suspected generic error prefixes and standalone error stems are held back
        // from SSE so normal technical prose starting with e.g. "出错了：" or
        // "Something went wrong in line 12..." can diverge and stream without false interception.
        if has_new
            && !text.is_empty()
            && !generating
            && !waiting_input
            && emitted_text.trim().is_empty()
        {
            if let Some(marker) = detect_generic_fallback_error(&text) {
                debug!(
                    "Intercepted generic Gemini fallback error ({}) before SSE output on tab {}: {}",
                    marker,
                    tab.target_id,
                    preview_fallback_error(&text)
                );
                return Ok(WaitStreamOutcome::GenericError {
                    text,
                    audits: turn_audits,
                });
            }
        }

        // Stream any prose already emitted BEFORE the permission card so TTFT stays fast.
        // Always keep `last_text` synchronized with DOM text even while holding a suspected generic
        // error prefix so short legitimate replies (e.g. "Sorry", "出错") still reach the settle branch.
        let mut holding_generic_error_prefix = false;
        if has_new && !text.is_empty() {
            let hold_for_generic_error = emitted_text.trim().is_empty()
                && !settled
                && (is_generic_fallback_error_prefix(&text)
                    || (generating && detect_generic_fallback_error(&text).is_some()));
            holding_generic_error_prefix = hold_for_generic_error;
            if !hold_for_generic_error {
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

            let prompt_id_for_cancel = prompt.id.clone();
            let resolution = tokio::select! {
                biased;
                _ = wait_turn_cancelled(cancel) => {
                    info!(
                        "SSE client disconnected during permission wait; cancelling pending prompt {} and clicking Stop on tab {}",
                        prompt_id_for_cancel,
                        tab.target_id
                    );
                    permission_broker.cancel_projected(&prompt_id_for_cancel).await;
                    *stop_confirmed =
                        stop_generation_for_cancel(tab, Duration::from_millis(1200)).await;
                    return Err(BridgeError::Cancelled(
                        "SSE client disconnected during permission confirmation".into(),
                    ));
                }
                res = permission_broker.resolve_detailed(permission_mode, prompt.clone(), deadline) => res?,
            };
            let decision = resolution.decision;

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
                decision_source: resolution.decision_source.clone(),
                reason: resolution.reason.clone(),
                matched_rule_id: resolution.matched_rule_id.clone(),
                matched_rule_name: resolution.matched_rule_name.clone(),
                duration_ms: Some(resolution.duration_ms),
            };
            info!(
                mode = %permission_mode.as_str(),
                decision = %decision.as_str(),
                source = %resolution.decision_source,
                kind = %prompt.kind.as_str(),
                title = %prompt.title,
                targets = ?prompt.targets,
                method = %click_method,
                "⚡ Permission confirmation card handled"
            );
            permission_broker.record_audit(audit.clone()).await;
            turn_audits.push(audit);
            progress_tracker.reset(Instant::now());
            continue;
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
            if include_thoughts && !thought_text.is_empty() {
                if let Some(ttx) = thought_tx {
                    if let Some(tdelta) = compute_stream_delta(&emitted_thoughts, &thought_text) {
                        let _ = ttx.send(tdelta);
                        *emitted_any = true;
                    }
                }
                last_thoughts = thought_text;
            }
            if let Some(tx) = delta_tx {
                if let Some(delta) = compute_stream_delta(&emitted_text, &text) {
                    let _ = tx.send(delta);
                    *emitted_any = true;
                }
            }
            return Ok(WaitStreamOutcome::Completed {
                content: text,
                thoughts: (include_thoughts && !last_thoughts.is_empty()).then_some(last_thoughts),
                ttft_ms,
                audits: turn_audits,
                resumed_in_place,
            });
        }

        let has_output = *emitted_any || (!last_text.is_empty() && !holding_generic_error_prefix);
        let visible_utf16 = if has_new { text.encode_utf16().count() } else { 0 };
        if let Some(stalled_dur) = progress_tracker.observe(
            DomProgressSnapshot {
                count: resp_count,
                text_utf16_len: visible_utf16,
                thought_len,
                status_sig,
                paused_for_input: waiting_input || has_pending_card,
            },
            Instant::now(),
            has_output,
        ) {
            let elapsed_secs = stalled_dur.as_secs();
            if !allow_stall_recovery {
                stop_generation(tab).await;
                return Err(BridgeError::Timeout(format!(
                    "Gemini Web response stalled with no DOM progress for {elapsed_secs}s after auto-stop retry"
                )));
            }
            if has_output {
                return Ok(WaitStreamOutcome::StalledMidStream {
                    partial_text: last_text,
                    partial_thoughts: (include_thoughts && !last_thoughts.is_empty())
                        .then_some(last_thoughts),
                    ttft_ms,
                    elapsed_secs,
                    audits: turn_audits,
                });
            }
            return Ok(WaitStreamOutcome::StalledPreOutput {
                elapsed_secs,
                audits: turn_audits,
            });
        }

        // Brief 18ms coalesce yield while actively streaming tokens so rapid character
        // mutations batch smoothly without saturating the CDP WebSocket.
        if has_new && generating && !last_text.is_empty() {
            tokio::select! {
                biased;
                _ = wait_turn_cancelled(cancel) => {
                    info!(
                        "SSE client disconnected during stream coalesce; clicking Stop on tab {}",
                        tab.target_id
                    );
                    *stop_confirmed =
                        stop_generation_for_cancel(tab, Duration::from_millis(1200)).await;
                    return Err(BridgeError::Cancelled(
                        "SSE client disconnected mid-stream".into(),
                    ));
                }
                _ = tokio::time::sleep(Duration::from_millis(18)) => {}
            }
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
        if (!email && window.WIZ_global_data) {
            const wizEmail = String(window.WIZ_global_data.oPEP7c || '');
            const m = wizEmail.match(emailRegex) || JSON.stringify(window.WIZ_global_data).match(emailRegex);
            if (m) email = m[0];
        }
        let planTier = 'Standard';
        const pillText = Array.from(document.querySelectorAll('.remy-plan-pill, [data-test-id*="plan-pill"], .plan-badge'))
            .map(el => (el.innerText || el.getAttribute('aria-label') || '').trim())
            .join(' ');
        const bodyText = pillText + ' ' + (document.body?.innerText || '').slice(0, 3500);
        if (/\bUltra\b/i.test(pillText) || /\bGemini\s+Ultra\b|\bAI\s+Ultra\b/i.test(bodyText)) planTier = 'Ultra';
        else if (/\b(Pro|Advanced)\b/i.test(pillText) || /\bGemini\s+Advanced\b|\bGemini\s+Pro\b|\bAI\s+Pro\b/i.test(bodyText)) planTier = 'Pro';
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
        if (!email && window.WIZ_global_data) {
            const wizEmail = String(window.WIZ_global_data.oPEP7c || '');
            const m = wizEmail.match(emailRegex) || JSON.stringify(window.WIZ_global_data).match(emailRegex);
            if (m) email = m[0];
        }

        let planTier = 'Standard';
        const pillText = Array.from(document.querySelectorAll('.remy-plan-pill, [data-test-id*="plan-pill"], .plan-badge'))
            .map(el => (el.innerText || el.getAttribute('aria-label') || '').trim())
            .join(' ');
        const headerText = pillText + ' ' + (document.body?.innerText || '').slice(0, 4000);
        if (/\bUltra\b/i.test(pillText) || /\bGemini\s+Ultra\b|\bAI\s+Ultra\b/i.test(headerText)) planTier = 'Ultra';
        else if (/\b(Pro|Advanced)\b/i.test(pillText) || /\bGemini\s+Advanced\b|\bGemini\s+Pro\b|\bAI\s+Pro\b/i.test(headerText)) planTier = 'Pro';

        const banners = [];
        const quotaHintRe = /上限|限额|额度|配额|用尽|用完|恢复|重置|稍后再试|limit|quota|exhaust|cap\s+reached|try\s+again/i;
        const alertNodes = Array.from(document.querySelectorAll(
            '[role="alert"], .mat-mdc-snack-bar-container, .limit-banner, .upsell-banner, .quota-banner, .gem-banner-container'
        ));
        for (const n of alertNodes) {
            if (n.classList.contains('cdk-visually-hidden') || n.closest('.cdk-visually-hidden')) continue;
            if (n.offsetParent === null && n.getClientRects().length === 0) continue;
            const t = (n.innerText || n.textContent || '').replace(/\s+/g, ' ').trim();
            if (!t || t.length >= 300) continue;
            // Ignore permission confirmation banners (e.g. 关联文件夹)
            if (t.includes('关联文件夹') || t.includes('允许访问以下文件夹')) continue;
            if (quotaHintRe.test(t) || n.classList.contains('limit-banner') || n.classList.contains('mat-mdc-snack-bar-container')) {
                if (!banners.includes(t)) banners.push(t);
            }
        }

        const mapModelId = (txt) => {
            const low = txt.toLowerCase();
            if (low.includes('carbon') || low.includes('ultra')) return 'gemini-4-carbon';
            if (low.includes('hydrogen') || txt.includes('氢')) return 'gemini-4-hydrogen';
            if (low.includes('neon') || low.includes('thinking') || low.includes('pro') || txt.includes('思考')) return 'gemini-4-neon';
            if (low.includes('helium') || low.includes('fast') || low.includes('flash') || txt.includes('快速') || txt.includes('氦')) return 'gemini-4-helium';
            return 'gemini-web-auto';
        };

        const closeOverlays = async () => {
            document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', code: 'Escape', keyCode: 27, bubbles: true }));
            document.querySelectorAll('.cdk-overlay-backdrop.cdk-overlay-backdrop-showing').forEach(b => b.click());
            await sleep(25);
        };

        let activeModel = '';
        const picker = document.querySelector(
            '[data-test-id="bard-mode-menu-button"], ' +
            '.pill-ui-logo-container button.input-area-switch, ' +
            '.trailing-actions-wrapper.with-model-picker button.input-area-switch, ' +
            'button.input-area-switch[aria-label*="模式"], ' +
            'button.input-area-switch[aria-label*="mode" i], ' +
            'bard-mode-switcher button, ' +
            'button[aria-label*="模式选择器"], ' +
            'button[aria-label*="mode picker" i]'
        );

        const models = [];
        if (picker) {
            const pickerAria = (picker.getAttribute('aria-label') || '').trim();
            const pickerText = (picker.innerText || '').replace(/\s+/g, ' ').trim();
            const mCn = pickerAria.match(/当前模式为[“"']?([^”"']+)[”"']?/);
            const mEn = pickerAria.match(/current mode is ["'“]?([^"'”]+)["'”]?/i);
            activeModel = (mCn && mCn[1]) ? mCn[1].trim() : ((mEn && mEn[1]) ? mEn[1].trim() : pickerText);

            await closeOverlays();
            picker.click();
            let items = [];
            for (let i = 0; i < 10; i++) {
                await sleep(45);
                items = Array.from(document.querySelectorAll(
                    '.cdk-overlay-container [role="menuitem"], ' +
                    '.cdk-overlay-container [role="menuitemradio"], ' +
                    '.cdk-overlay-container [role="option"], ' +
                    '.cdk-overlay-container button.mat-mdc-menu-item, ' +
                    '.cdk-overlay-container .bard-mode-list-button'
                )).filter(el => el.offsetParent !== null || el.getClientRects().length > 0);
                if (items.length > 0) break;
            }

            const pureCtaRe = /^(升级|开始使用|试用|了解详情|管理订阅|upgrade|try\s+now|get\s+started|learn\s+more|manage)$/i;
            const seenLabels = new Set();
            for (const item of items) {
                const raw = (item.innerText || item.getAttribute('aria-label') || '').trim();
                if (!raw) continue;
                const lines = raw.split(/\r?\n/).map(s => s.trim()).filter(Boolean);
                const label = (lines[0] || raw).replace(/\s+/g, ' ').trim();
                if (!label || pureCtaRe.test(label) || seenLabels.has(label)) continue;
                // Skip pure promotional banner rows that contain no model identifier and only upsell text
                if (lines.length === 1 && /^(升级到|upgrade\s+to)/i.test(label)) continue;
                seenLabels.add(label);

                const restLines = lines.slice(1).filter(l => !pureCtaRe.test(l));
                let note = restLines.join(' · ');
                const isSelected = item.getAttribute('aria-checked') === 'true'
                    || item.getAttribute('aria-selected') === 'true'
                    || item.classList.contains('is-selected')
                    || (activeModel && label.toLowerCase() === activeModel.toLowerCase());
                if (isSelected && !activeModel) activeModel = label;

                const disabled = Boolean(
                    item.disabled
                    || item.getAttribute('aria-disabled') === 'true'
                    || item.classList.contains('mat-mdc-menu-item-disabled')
                );
                const hasQuotaWords = /已达|上限|限额|额度|配额|用完|用尽|恢复|重置|明天|稍后再试|limit|quota|reached|exhaust|reset|try\s+again/i.test(raw);
                const hasUpgradeWords = /升级|订阅|upgrade|subscribe|plus|ultra\s+only/i.test(raw);

                let status = 'available';
                if (hasQuotaWords || (disabled && !hasUpgradeWords)) {
                    status = 'limited';
                } else if (hasUpgradeWords && (disabled || !isSelected)) {
                    status = 'upgrade_required';
                }
                if (isSelected && !note) {
                    note = '当前选中模型';
                }

                models.push({
                    modelId: mapModelId(label + ' ' + note),
                    label,
                    status,
                    note: note || ''
                });
            }
            await closeOverlays();
        }

        if (models.length === 0 && activeModel) {
            models.push({
                modelId: mapModelId(activeModel),
                label: activeModel,
                status: 'unknown',
                note: '当前页面激活模型（菜单未展开或处于锁定态，未确认配额状态）'
            });
        }

        return { email, planTier, activeModel, banners, models };
    })()"#;
    tab.eval_json(script).await
}

#[cfg(test)]
mod pool_unit_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_picker_labels_and_proto_thinking_enums_accurately() {
        assert_eq!(map_picker_label_to_model_id("Neon"), Some("gemini-4-neon"));
        assert_eq!(map_picker_label_to_model_id("当前模式为“思考 (Pro)”"), Some("gemini-4-neon"));
        assert_eq!(map_picker_label_to_model_id("Carbon Ultra"), Some("gemini-4-carbon"));
        assert_eq!(map_picker_label_to_model_id("Helium 快速"), Some("gemini-4-helium"));
        assert_eq!(map_picker_label_to_model_id("Hydrogen 氢"), Some("gemini-4-hydrogen"));
        assert_eq!(map_picker_label_to_model_id(""), None);

        assert_eq!(proto_enum_to_thinking_level(1), Some("low"));
        assert_eq!(proto_enum_to_thinking_level(4), Some("medium"));
        assert_eq!(proto_enum_to_thinking_level(2), Some("high"));
        assert_eq!(proto_enum_to_thinking_level(0), None);
    }

    #[tokio::test]
    async fn cancel_token_wakes_immediately_and_raii_counter_guard_never_leaks() {
        let (handle, mut token) = TurnCancelHandle::new();
        assert!(!token.is_cancelled());
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_task = Arc::clone(&counter);

        let started = Instant::now();
        let worker = tokio::spawn(async move {
            let _guard = AtomicCounterGuard::new(&counter_task);
            token.cancelled().await;
            "stopped"
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        handle.cancel();
        let out = tokio::time::timeout(Duration::from_millis(500), worker)
            .await
            .expect("worker must wake promptly on cancel")
            .expect("worker join ok");
        assert_eq!(out, "stopped");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(counter.load(Ordering::Relaxed), 0);

        // Even a hard abort must decrement the RAII counter guard.
        let counter_abort = Arc::clone(&counter);
        let hung = tokio::spawn(async move {
            let _guard = AtomicCounterGuard::new(&counter_abort);
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        hung.abort();
        let _ = hung.await;
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn execute_turn_returns_cancelled_immediately_when_pre_cancelled_without_error_streak() {
        let pool = WebPool::dummy_for_test();
        let (handle, token) = TurnCancelHandle::new();
        handle.cancel();

        let err = pool
            .execute_turn_with_channels(
                TurnRequest {
                    session_key: Some("s1".into()),
                    model: "gemini-web-auto".into(),
                    thinking_level: None,
                    include_thoughts: false,
                    full_prompt: "hi".into(),
                    delta_prompt: None,
                    full_attachments: Default::default(),
                    delta_attachments: Default::default(),
                    task_mode: None,
                    permission_mode: None,
                    account_id: None,
                },
                TurnStreamChannels {
                    cancel: Some(token),
                    ..TurnStreamChannels::default()
                },
            )
            .await
            .expect_err("pre-cancelled turn must fail with Cancelled");

        assert!(matches!(err, BridgeError::Cancelled(_)));
        assert_eq!(pool.active_slots.load(Ordering::Relaxed), 0);
        assert_eq!(pool.queued_requests.load(Ordering::Relaxed), 0);
        assert_eq!(pool.consecutive_errors.load(Ordering::Relaxed), 0);
        assert_eq!(pool.total_errors.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn checkout_guard_clears_detached_session_binding_on_drop() {
        let pool = WebPool::dummy_for_test();
        let tab = CdpTab::dummy_for_test("tab-test-1");
        {
            let mut slots = pool.tab_slots.lock().await;
            slots.push(ManagedTabSlot {
                id: 1,
                tab: tab.clone(),
                account_id: "u0".into(),
                current_session: Some("sess-old".into()),
                current_url: Some("https://gemini.google.com/app/old".into()),
                in_use: true,
                is_blank: false,
                task_mode_active: false,
                last_used: Instant::now(),
            });
        }
        {
            let _guard = TabSlotCheckoutGuard::new(
                1,
                tab,
                Arc::clone(&pool.tab_slots),
                true,
            );
            // Dropped without disarming (simulates abort during page switch)
        }
        let slots = pool.tab_slots.lock().await;
        assert_eq!(slots.len(), 1);
        assert!(!slots[0].in_use);
        assert!(slots[0].current_session.is_none());
        assert!(slots[0].current_url.is_none());
    }

    #[tokio::test]
    async fn temp_prompt_file_guard_cleans_up_on_drop_and_select_cancel() {
        let dir = std::env::temp_dir().join(format!("gb_r3_tmp_test_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("create temp test dir");

        // 1. Direct scope drop removes plaintext prompt file.
        let direct_path = {
            let guard = TempPromptFileGuard::create_in(&dir, "secret prompt payload")
                .expect("create guard");
            let p = guard.path().to_path_buf();
            assert!(p.exists(), "temp file must exist while guard is alive");
            p
        };
        assert!(
            !direct_path.exists(),
            "temp file must be deleted when guard drops"
        );

        // 2. Dropping a suspended async future via tokio::select! cancels and deletes file immediately.
        let (tx, rx) = tokio::sync::oneshot::channel::<PathBuf>();
        let (cancel_handle, cancel_token) = TurnCancelHandle::new();
        let dir_for_fut = dir.clone();
        let fut = async move {
            let _guard = TempPromptFileGuard::create_in(&dir_for_fut, "long sensitive history")
                .expect("create guard inside future");
            let _ = tx.send(_guard.path().to_path_buf());
            tokio::time::sleep(Duration::from_secs(30)).await;
        };
        let mut cancel_opt = Some(cancel_token.clone());
        let recorded_path = Arc::new(std::sync::Mutex::new(None::<PathBuf>));
        let recorded_clone = Arc::clone(&recorded_path);
        tokio::spawn(async move {
            if let Ok(p) = rx.await {
                assert!(p.exists(), "temp file must exist while future is suspended");
                *recorded_clone.lock().unwrap() = Some(p);
                cancel_handle.cancel();
            }
        });
        {
            tokio::select! {
                biased;
                _ = wait_turn_cancelled(&mut cancel_opt) => {}
                _ = fut => panic!("future should have been cancelled"),
            }
        }
        // `cancel_token` still tracks cancelled state
        assert!(cancel_token.is_cancelled());
        let cancelled_path = recorded_path
            .lock()
            .unwrap()
            .clone()
            .expect("path must be recorded before cancel");
        assert!(
            !cancelled_path.exists(),
            "temp file {:?} must be deleted immediately when select! drops future",
            cancelled_path
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unowned_cross_account_slot_never_matches_previous_account_after_cancel() {
        let pool = WebPool::dummy_for_test();
        let tab = CdpTab::dummy_for_test("tab-cross-1");
        {
            let mut slots = pool.tab_slots.lock().await;
            slots.push(ManagedTabSlot {
                id: 7,
                tab: tab.clone(),
                account_id: String::new(), // cleared upon cross-account checkout
                current_session: None,
                current_url: None,
                in_use: true,
                is_blank: false,
                task_mode_active: false,
                last_used: Instant::now(),
            });
        }
        {
            let _guard = TabSlotCheckoutGuard::new(7, tab, Arc::clone(&pool.tab_slots), true);
            // Dropped when cancelled during cross-account navigation/settle
        }
        let slots = pool.tab_slots.lock().await;
        assert_eq!(slots.len(), 1);
        assert!(!slots[0].in_use);
        assert!(slots[0].account_id.is_empty());
        assert_ne!(slots[0].account_id, "u0");
        assert_ne!(slots[0].account_id, "u1");
    }

    #[test]
    fn attachment_readiness_check_rejects_partial_loading_or_error_states() {
        // Exact expected count & ready=true passes (both `chips` and `count` shapes)
        assert!(evaluate_attachment_readiness_response(
            &json!({ "ready": true, "chips": 2, "loading": 0, "error": "" }),
            2
        )
        .is_ok());
        assert!(evaluate_attachment_readiness_response(
            &json!({ "ready": true, "count": 2 }),
            2
        )
        .is_ok());

        // Partial readiness (only 1 of 2 chips visible) MUST fail
        assert!(evaluate_attachment_readiness_response(
            &json!({ "ready": true, "chips": 1, "loading": 0 }),
            2
        )
        .is_err());

        // Still uploading (loading > 0) MUST fail
        assert!(evaluate_attachment_readiness_response(
            &json!({ "ready": true, "chips": 2, "loading": 1 }),
            2
        )
        .is_err());

        // Explicit ready=false MUST fail
        assert!(evaluate_attachment_readiness_response(
            &json!({ "ready": false, "chips": 2, "loading": 0 }),
            2
        )
        .is_err());

        // Page upload error alert MUST fail even if chips present
        assert!(evaluate_attachment_readiness_response(
            &json!({ "ready": true, "chips": 2, "loading": 0, "error": "Unsupported file type" }),
            2
        )
        .is_err());

        // Missing count/chips field MUST fail
        assert!(evaluate_attachment_readiness_response(&json!({ "ready": true }), 1).is_err());
    }

    #[tokio::test]
    async fn failed_cross_account_patrol_borrow_clears_slot_ownership() {
        let dir = std::env::temp_dir().join(format!("gb_pool_borrow_{}", Uuid::new_v4().simple()));
        let mut cfg = WebPoolConfig::default();
        cfg.accounts_path = Some(dir.join("accounts.json"));
        cfg.initial_authusers = vec![0, 1];
        let pool = WebPool::new_offline_for_test(cfg);
        let tab = CdpTab::dummy_for_test("target-u0-warm");

        // Park an idle unpinned warm slot belonging to u0
        {
            let mut slots = pool.tab_slots.lock().await;
            slots.push(ManagedTabSlot {
                id: 42,
                tab,
                account_id: "u0".to_string(),
                current_session: None,
                current_url: Some("https://gemini.google.com/u/0/app".to_string()),
                in_use: false,
                is_blank: true,
                task_mode_active: false,
                last_used: Instant::now(),
            });
        }

        // Probing u1 silently borrows u0's unpinned slot and fails on offline tab.
        // Regardless of failure/removal, u0 must NEVER see that slot still owned by "u0" with stale URL.
        let _ = pool.probe_account_quota_inner("u1", true).await;
        let slots = pool.tab_slots.lock().await;
        for s in slots.iter() {
            assert_ne!(
                s.account_id, "u0",
                "borrowed slot must not retain previous account ownership after cross-account probe failure"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_generic_fallback_errors_and_holds_prefixes_before_streaming() {
        assert!(detect_generic_fallback_error(
            "I encountered an error doing what you asked. Please try again."
        )
        .is_some());
        assert!(detect_generic_fallback_error("I encountered an error").is_some());
        assert!(detect_generic_fallback_error("I'm sorry, I encountered an error.").is_some());
        assert!(detect_generic_fallback_error("There was an error generating a response.").is_some());
        assert!(detect_generic_fallback_error("Something went wrong (5)").is_some());
        assert!(
            detect_generic_fallback_error("由于程序代码的局限，我无法继续完成该请求。").is_some()
        );
        assert!(detect_generic_fallback_error("由於程式碼的侷限").is_some());
        // Common Simplified & Traditional Chinese Gemini Web generic fallback short replies
        for cn_err in [
            "出错了",
            "出错了，请稍后重试。",
            "出错了，请稍后再试",
            "出錯了，請稍後重試。",
            "出了点问题",
            "出了点问题，请稍后重试。",
            "出了点问题，无法生成内容",
            "出了點問題",
            "出了點問題，請稍後重試。",
            "出了點問題，請稍後再試。",
            "出了些问题",
            "出现错误",
            "出现错误，请稍后重试。",
            "出现了错误",
            "发生错误",
            "发生了错误",
            "发生了错误，请稍后再试。",
            "發生錯誤，請稍後再試。",
            "抱歉，出了点问题",
            "抱歉，出错了。",
            "处理您的请求时出错，请稍后再试。",
            "生成回复时出错",
        ] {
            assert!(
                detect_generic_fallback_error(cn_err).is_some(),
                "expected Chinese generic fallback error to be intercepted: {cn_err}"
            );
        }
        // Normal technical replies mentioning, quoting, or starting with error terms MUST NOT be falsely intercepted
        for normal_prose in [
            "Here is a normal answer about Rust ownership.",
            "在 Rust 中当函数出现错误时，通常返回 Result<T, E>。",
            "如果服务发生错误，请检查日志并确认端口配置。",
            "出错了怎么办？首先检查网络连接，再确认配置文件。",
            "出现错误的原因是配置文件缺少必填字段 port，请补齐后重启。",
            "出错了：第 42 行存在未闭合的花括号，请检查函数体末尾。",
            "发生错误时请检查返回的 Result<T, E> 并打印上下文日志。",
            "出了点问题，不过我们可以按以下三步排查：1. 查端口 2. 看日志 3. 重启服务。",
            "There was an error in your unit test mock because the timeout was set to 1ms instead of 5000ms.",
            "Something went wrong in line 12 of your Rust code because the mutex was poisoned.",
            "When debugging the gateway, seeing Something went wrong in the browser UI usually means the upstream session dropped.",
            "如果你在页面看到「出错了，请稍后重试。」提示，通常是因为上游会话临时异常或网络抖动。",
        ] {
            assert!(
                detect_generic_fallback_error(normal_prose).is_none(),
                "normal technical prose must NOT be falsely intercepted: {normal_prose}"
            );
        }
        // Short incomplete prefix alone must NOT be misclassified as a confirmed error so short replies can settle
        assert!(detect_generic_fallback_error("出错").is_none());
        assert!(detect_generic_fallback_error("抱歉").is_none());
        assert!(detect_generic_fallback_error("There was an").is_none());
        let long_normal = format!(
            "I encountered an error doing what you asked, but this is a long quoted explanation. {}",
            "x".repeat(420)
        );
        assert!(detect_generic_fallback_error(&long_normal).is_none());

        assert!(is_generic_fallback_error_prefix("I encount"));
        assert!(is_generic_fallback_error_prefix("\"I encountered"));
        assert!(is_generic_fallback_error_prefix("There was"));
        assert!(is_generic_fallback_error_prefix("There was an error"));
        assert!(is_generic_fallback_error_prefix("Something went"));
        assert!(is_generic_fallback_error_prefix("Something went wrong"));
        assert!(is_generic_fallback_error_prefix("由于程序"));
        assert!(is_generic_fallback_error_prefix("很抱歉，由于程序"));
        assert!(is_generic_fallback_error_prefix("出错"));
        assert!(is_generic_fallback_error_prefix("出错了"));
        assert!(is_generic_fallback_error_prefix("出了点"));
        assert!(is_generic_fallback_error_prefix("出了点问题"));
        assert!(is_generic_fallback_error_prefix("出现"));
        assert!(is_generic_fallback_error_prefix("出现错误"));
        assert!(is_generic_fallback_error_prefix("发生"));
        assert!(is_generic_fallback_error_prefix("发生错误"));
        assert!(is_generic_fallback_error_prefix("發生"));
        assert!(is_generic_fallback_error_prefix("抱歉"));
        assert!(is_generic_fallback_error_prefix("抱歉，出了"));
        assert!(!is_generic_fallback_error_prefix("I can help you with that"));
        assert!(!is_generic_fallback_error_prefix("Here is the answer"));
        assert!(!is_generic_fallback_error_prefix("很抱歉，我无法完成这个请求"));
        assert!(!is_generic_fallback_error_prefix("在 Rust 中出现错误"));
        assert!(!is_generic_fallback_error_prefix("出错了：第 42 行存在未闭合的花括号"));
        assert!(!is_generic_fallback_error_prefix("Something went wrong in line 12"));
    }

    #[test]
    fn thinking_mode_policy_keeps_chat_hook_read_only_and_only_rewrites_in_task() {
        assert_eq!(
            thinking_native_level_for_mode(false, Some("medium")),
            Some("medium")
        );
        assert_eq!(thinking_native_level_for_mode(true, Some("medium")), None);
        assert!(thinking_protocol_write_allowed(true));
        assert!(!thinking_protocol_write_allowed(false));

        assert_eq!(
            resolve_effort_from_observation(4, Some("low"), false, "gemini-4-neon").as_deref(),
            Some("medium")
        );
        assert_eq!(
            resolve_effort_from_observation(1, Some("high"), false, "gemini-4-neon").as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_effort_from_observation(0, Some("medium"), false, "gemini-4-neon").as_deref(),
            Some("medium")
        );
        assert_eq!(
            resolve_effort_from_observation(0, None, true, "gemini-4-neon").as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_effort_from_observation(0, None, true, "gemini-4-helium"),
            None
        );

        let chat_hook = build_thinking_protocol_hook_script(0, false);
        let task_hook = build_thinking_protocol_hook_script(4, true);
        assert!(chat_hook.contains("window.__gbAllowThinkingWrite = false;"));
        assert!(task_hook.contains("window.__gbAllowThinkingWrite = true;"));
        for hook in [&chat_hook, &task_hook] {
            assert!(hook.contains("window.__gbLastSentThinkingEnum = 0;"));
            assert!(hook.contains("const allowWrite = Boolean(window.__gbAllowThinkingWrite);"));
            // Must never append f16 tail bytes (`ext[bytes.length] = 0x80`) to processSession headers.
            assert!(!hook.contains("ext[bytes.length]"));
            assert!(!hook.contains("new Uint8Array(bytes.length + 3)"));
        }
    }

    #[test]
    fn submit_and_temp_chat_guards_keep_expected_windows_stop_exclusion_and_triple_dom_fields() {
        assert_eq!(TEMP_CHAT_CDP_FALLBACK_DEBOUNCE_MS, 950);
        assert_eq!(SUBMIT_COMPOSER_CLEAR_WINDOW_MS, 1250);
        assert_eq!(TRIPLE_DOM_VERIFY_SAMPLES, 3);
        let click = build_submit_click_script();
        let state = build_submit_state_script();
        for script in [&click, &state] {
            assert!(!script.contains("/*__SUBMIT_HELPERS__*/"));
            assert!(script.contains("isStopControl"));
            assert!(script.contains("hasVisibleStop"));
            assert!(script.contains("!isStopControl(btn)"));
            assert!(script.contains("!isStopControl(b)"));
        }
        assert!(click.contains("if (hasVisibleStop())"));
        for field in [
            "editorPresent",
            "editorEmpty",
            "hasText",
            "pendingAttachmentChips",
            "stopVisible",
            "thinkingOrBusy",
            "userQueryCount",
            "latestUserQueryText",
            "modelResponseCount",
            "sendButtonAvailable",
        ] {
            assert!(
                state.contains(field),
                "submit state script must expose triple-DOM field '{field}'"
            );
        }
    }
}
