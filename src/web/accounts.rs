use crate::error::BridgeError;
use crate::protocol::now_unix_ts;
use crate::web::pi_config::atomic_write_file;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use uuid::Uuid;

pub const DEFAULT_PATROL_INTERVAL_SECS: u64 = 600;
pub const MIN_PATROL_INTERVAL_SECS: u64 = 60;
pub const MAX_PATROL_INTERVAL_SECS: u64 = 86_400;
const MAX_QUOTA_ALERTS: usize = 50;
const MAX_PERSISTED_QUOTA_ALERTS: usize = 30;
const CURRENT_SCHEMA_VERSION: u32 = 2;

/// Default persistence file for multi-account definitions.
pub fn default_accounts_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("GEMINI_BRIDGE_ACCOUNTS_PATH") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local_app_data)
            .join("gemini-bridge")
            .join("accounts.json");
    }
    std::env::temp_dir().join("gemini-bridge-accounts.json")
}

pub fn build_account_app_url(authuser: u32, custom_url: Option<&str>) -> String {
    if let Some(u) = custom_url.map(str::trim).filter(|s| !s.is_empty()) {
        return u.trim_end_matches('/').to_string();
    }
    let scheme = "https";
    let host = "gemini.google.com";
    format!("{scheme}://{host}/u/{authuser}/app")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountConfig {
    pub id: String,
    pub label: String,
    pub authuser: u32,
    #[serde(default)]
    pub app_url: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub plan_tier: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub priority: u32,
}

fn default_true() -> bool {
    true
}

impl AccountConfig {
    pub fn resolved_app_url(&self) -> String {
        build_account_app_url(self.authuser, self.app_url.as_deref())
    }

    pub fn display_name(&self) -> String {
        if let Some(ref email) = self.email {
            if !email.trim().is_empty() {
                return email.trim().to_string();
            }
        }
        if !self.label.trim().is_empty() {
            return self.label.trim().to_string();
        }
        format!("u{}", self.authuser)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountStatus {
    Ready,
    Cooldown,
    Exhausted,
    LoginRequired,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SchedulingStrategy {
    /// Priority sequential relay (A -> B -> C when active account hits quota/login limit).
    #[default]
    Relay,
    /// Route specific models to configured accounts; falls back when auto_relay is enabled.
    ModelRouting,
    /// Spread traffic across ready accounts using least in-flight / least recent dispatches.
    LoadBalance,
}

impl SchedulingStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Relay => "relay",
            Self::ModelRouting => "model_routing",
            Self::LoadBalance => "load_balance",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "relay" | "sequential" | "sequential_relay" => Some(Self::Relay),
            "model_routing" | "model-routing" | "model" | "by_model" => Some(Self::ModelRouting),
            "load_balance" | "load-balance" | "balanced" | "balance" => Some(Self::LoadBalance),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuotaPatrolConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_patrol_interval_secs")]
    pub interval_secs: u64,
    #[serde(default = "default_true")]
    pub only_when_idle: bool,
}

fn default_patrol_interval_secs() -> u64 {
    DEFAULT_PATROL_INTERVAL_SECS
}

impl Default for QuotaPatrolConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: DEFAULT_PATROL_INTERVAL_SECS,
            only_when_idle: true,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct QuotaPatrolStatus {
    pub enabled: bool,
    pub interval_secs: u64,
    pub only_when_idle: bool,
    pub running: bool,
    pub runs_total: u64,
    pub last_run_ts: Option<u64>,
    pub next_run_ts: Option<u64>,
    pub last_outcome: Option<String>,
    pub last_checked_accounts: usize,
    pub last_reused_tabs: usize,
    pub active_alert_count: usize,
    pub unacknowledged_alert_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaAlertLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaAlertKind {
    Exhausted,
    ModelLimited,
    Recovered,
    LoginRequired,
    PatrolError,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaAlert {
    pub id: String,
    pub ts: u64,
    pub level: QuotaAlertLevel,
    pub kind: QuotaAlertKind,
    pub account_id: String,
    pub account_display: String,
    #[serde(default)]
    pub model: Option<String>,
    pub message: String,
    #[serde(default)]
    pub reset_hint: Option<String>,
    #[serde(default)]
    pub acknowledged: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExhaustedModelSnapshot {
    pub model_id: String,
    pub until_ts: u64,
    pub remaining_secs: u64,
    pub reset_hint: Option<String>,
}

/// RAII guard tracking an in-flight request against an account for `load_balance` scheduling.
pub struct AccountInFlightGuard {
    manager: Arc<AccountManager>,
    account_id: String,
}

impl Drop for AccountInFlightGuard {
    fn drop(&mut self) {
        self.manager.end_in_flight(&self.account_id);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelQuotaEntry {
    pub model_id: String,
    pub label: String,
    /// `available` | `limited` | `disabled` | `unknown`
    pub status: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountQuotaReport {
    pub account_id: String,
    pub authuser: u32,
    pub email: Option<String>,
    pub plan_tier: Option<String>,
    #[serde(default)]
    pub active_model: Option<String>,
    pub logged_in: bool,
    pub models: Vec<ModelQuotaEntry>,
    pub banners: Vec<String>,
    pub reset_hint: Option<String>,
    pub checked_at: u64,
}

#[derive(Debug, Clone)]
pub struct AccountTarget {
    pub id: String,
    #[allow(dead_code)]
    pub label: String,
    pub authuser: u32,
    pub app_url: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountSnapshot {
    pub id: String,
    pub label: String,
    pub authuser: u32,
    pub app_url: String,
    pub email: Option<String>,
    pub plan_tier: Option<String>,
    pub enabled: bool,
    pub priority: u32,
    pub active: bool,
    pub status: AccountStatus,
    pub cooldown_remaining_secs: u64,
    pub cooldown_until_ts: Option<u64>,
    pub exhausted_models: Vec<String>,
    pub exhausted_model_details: Vec<ExhaustedModelSnapshot>,
    pub in_flight: usize,
    pub reset_hint: Option<String>,
    pub last_error: Option<String>,
    pub requests: u64,
    pub errors: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub quota_report: Option<AccountQuotaReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedExhaustedModel {
    until_ts: u64,
    #[serde(default)]
    reset_hint: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedAccountRuntimeState {
    #[serde(default)]
    status: Option<AccountStatus>,
    #[serde(default)]
    cooldown_until_ts: Option<u64>,
    #[serde(default)]
    exhausted_models: HashMap<String, PersistedExhaustedModel>,
    #[serde(default)]
    reset_hint: Option<String>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    quota_report: Option<AccountQuotaReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedAccounts {
    #[serde(default = "default_schema_version")]
    version: u32,
    #[serde(default)]
    active_account_id: Option<String>,
    #[serde(default = "default_true")]
    auto_relay: bool,
    #[serde(default)]
    strategy: SchedulingStrategy,
    #[serde(default)]
    model_routes: HashMap<String, String>,
    #[serde(default)]
    patrol: QuotaPatrolConfig,
    accounts: Vec<AccountConfig>,
    #[serde(default)]
    runtime_states: HashMap<String, PersistedAccountRuntimeState>,
    #[serde(default)]
    alerts: Vec<QuotaAlert>,
}

fn default_schema_version() -> u32 {
    1
}

struct ExhaustedModelEntry {
    until: Instant,
    until_ts: u64,
    reset_hint: Option<String>,
}

struct AccountRuntime {
    config: AccountConfig,
    status: AccountStatus,
    cooldown_until: Option<Instant>,
    cooldown_until_ts: Option<u64>,
    /// Per-model quota exhaustion map: `model_id -> ExhaustedModelEntry`
    exhausted_models: HashMap<String, ExhaustedModelEntry>,
    reset_hint: Option<String>,
    last_error: Option<String>,
    requests: u64,
    errors: u64,
    input_tokens: u64,
    output_tokens: u64,
    in_flight: usize,
    lb_dispatches: u64,
    quota_report: Option<AccountQuotaReport>,
}

impl AccountRuntime {
    fn from_config(config: AccountConfig) -> Self {
        let status = if config.enabled {
            AccountStatus::Ready
        } else {
            AccountStatus::Disabled
        };
        Self {
            config,
            status,
            cooldown_until: None,
            cooldown_until_ts: None,
            exhausted_models: HashMap::new(),
            reset_hint: None,
            last_error: None,
            requests: 0,
            errors: 0,
            input_tokens: 0,
            output_tokens: 0,
            in_flight: 0,
            lb_dispatches: 0,
            quota_report: None,
        }
    }

    fn restore_persisted_state(
        &mut self,
        state: PersistedAccountRuntimeState,
        now: Instant,
        now_ts: u64,
    ) -> bool {
        let mut pruned_expired = false;
        self.quota_report = state.quota_report;
        self.reset_hint = state.reset_hint;
        self.last_error = state.last_error;

        if let Some(ts) = state.cooldown_until_ts {
            if ts > now_ts {
                let rem = ts - now_ts;
                self.cooldown_until = Some(now + Duration::from_secs(rem));
                self.cooldown_until_ts = Some(ts);
            } else {
                pruned_expired = true;
            }
        }

        for (model_id, entry) in state.exhausted_models {
            if entry.until_ts > now_ts {
                let rem = entry.until_ts - now_ts;
                self.exhausted_models.insert(
                    model_id,
                    ExhaustedModelEntry {
                        until: now + Duration::from_secs(rem),
                        until_ts: entry.until_ts,
                        reset_hint: entry.reset_hint,
                    },
                );
            } else {
                pruned_expired = true;
            }
        }

        if !self.config.enabled {
            self.status = AccountStatus::Disabled;
        } else if state.status == Some(AccountStatus::LoginRequired) {
            self.status = AccountStatus::LoginRequired;
        } else if self.cooldown_until.is_some() {
            self.status = match state.status {
                Some(AccountStatus::Cooldown) => AccountStatus::Cooldown,
                _ => AccountStatus::Exhausted,
            };
        } else if !self.exhausted_models.is_empty() {
            self.status = AccountStatus::Cooldown;
        } else {
            self.status = AccountStatus::Ready;
            if pruned_expired {
                self.reset_hint = None;
                self.last_error = None;
            }
        }

        pruned_expired
    }

    fn to_persisted_state(&self, now: Instant) -> PersistedAccountRuntimeState {
        let cooldown_until_ts = self
            .cooldown_until
            .and_then(|u| (u > now).then_some(self.cooldown_until_ts).flatten());
        let mut exhausted_models = HashMap::new();
        for (model_id, entry) in &self.exhausted_models {
            if entry.until > now {
                exhausted_models.insert(
                    model_id.clone(),
                    PersistedExhaustedModel {
                        until_ts: entry.until_ts,
                        reset_hint: entry.reset_hint.clone(),
                    },
                );
            }
        }
        PersistedAccountRuntimeState {
            status: Some(self.status),
            cooldown_until_ts,
            exhausted_models,
            reset_hint: self.reset_hint.clone(),
            last_error: self.last_error.clone(),
            quota_report: self.quota_report.clone(),
        }
    }

    /// Refresh expired cooldowns and per-model exhaustions.
    /// Returns `(account_cooldown_recovered, recovered_models)` when transitions occur.
    fn refresh_expiry(&mut self, now: Instant) -> (bool, Vec<String>) {
        let mut recovered_models = Vec::new();
        self.exhausted_models.retain(|model_id, entry| {
            if entry.until > now {
                true
            } else {
                recovered_models.push(model_id.clone());
                false
            }
        });
        recovered_models.sort();

        let mut account_recovered = false;
        if let Some(until) = self.cooldown_until {
            if until <= now {
                self.cooldown_until = None;
                self.cooldown_until_ts = None;
                account_recovered = true;
            }
        }

        if !self.config.enabled {
            self.status = AccountStatus::Disabled;
            return (account_recovered, recovered_models);
        }

        if matches!(self.status, AccountStatus::Cooldown | AccountStatus::Exhausted) {
            if self.cooldown_until.is_none() && self.exhausted_models.is_empty() {
                self.status = AccountStatus::Ready;
                self.reset_hint = None;
                if account_recovered || !recovered_models.is_empty() {
                    self.last_error = None;
                }
            } else if self.cooldown_until.is_none() && !self.exhausted_models.is_empty() {
                self.status = AccountStatus::Cooldown;
            }
        }

        (account_recovered, recovered_models)
    }

    fn is_available_for_model(&self, model: &str, now: Instant) -> bool {
        if !self.config.enabled {
            return false;
        }
        if matches!(
            self.status,
            AccountStatus::Disabled | AccountStatus::LoginRequired
        ) {
            return false;
        }
        if let Some(until) = self.cooldown_until {
            if until > now {
                return false;
            }
        }
        if let Some(entry) = self.exhausted_models.get(model) {
            if entry.until > now {
                return false;
            }
        }
        true
    }

    fn to_target(&self) -> AccountTarget {
        AccountTarget {
            id: self.config.id.clone(),
            label: self.config.label.clone(),
            authuser: self.config.authuser,
            app_url: self.config.resolved_app_url(),
            display_name: self.config.display_name(),
        }
    }

    fn to_snapshot(&self, active_id: &str, now: Instant) -> AccountSnapshot {
        let cooldown_remaining_secs = self
            .cooldown_until
            .map(|u| u.saturating_duration_since(now).as_secs())
            .unwrap_or(0);
        let mut exhausted_model_details: Vec<ExhaustedModelSnapshot> = self
            .exhausted_models
            .iter()
            .filter_map(|(m, entry)| {
                (entry.until > now).then(|| ExhaustedModelSnapshot {
                    model_id: m.clone(),
                    until_ts: entry.until_ts,
                    remaining_secs: entry.until.saturating_duration_since(now).as_secs(),
                    reset_hint: entry.reset_hint.clone(),
                })
            })
            .collect();
        exhausted_model_details.sort_by(|a, b| a.model_id.cmp(&b.model_id));
        let exhausted_models: Vec<String> = exhausted_model_details
            .iter()
            .map(|d| d.model_id.clone())
            .collect();

        AccountSnapshot {
            id: self.config.id.clone(),
            label: self.config.label.clone(),
            authuser: self.config.authuser,
            app_url: self.config.resolved_app_url(),
            email: self.config.email.clone(),
            plan_tier: self.config.plan_tier.clone(),
            enabled: self.config.enabled,
            priority: self.config.priority,
            active: self.config.id == active_id,
            status: self.status,
            cooldown_remaining_secs,
            cooldown_until_ts: if cooldown_remaining_secs > 0 {
                self.cooldown_until_ts
            } else {
                None
            },
            exhausted_models,
            exhausted_model_details,
            in_flight: self.in_flight,
            reset_hint: self.reset_hint.clone(),
            last_error: self.last_error.clone(),
            requests: self.requests,
            errors: self.errors,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            quota_report: self.quota_report.clone(),
        }
    }
}

struct ManagerInner {
    accounts: Vec<AccountRuntime>,
    active_id: String,
    auto_relay: bool,
    strategy: SchedulingStrategy,
    model_routes: HashMap<String, String>,
    patrol: QuotaPatrolConfig,
    alerts: VecDeque<QuotaAlert>,
    relay_count: u64,
}

impl ManagerInner {
    fn sort_accounts(&mut self) {
        self.accounts
            .sort_by_key(|a| (a.config.priority, a.config.authuser, a.config.id.clone()));
    }

    fn ensure_valid_active(&mut self) {
        if self.accounts.is_empty() {
            self.accounts
                .push(AccountRuntime::from_config(default_account_for(0)));
        }
        if !self.accounts.iter().any(|a| a.config.id == self.active_id) {
            self.active_id = self
                .accounts
                .iter()
                .find(|a| a.config.enabled)
                .unwrap_or(&self.accounts[0])
                .config
                .id
                .clone();
        }
    }

    fn prune_stale_routes(&mut self) {
        let valid_ids: std::collections::HashSet<&str> = self
            .accounts
            .iter()
            .map(|a| a.config.id.as_str())
            .collect();
        self.model_routes
            .retain(|_, acc_id| valid_ids.contains(acc_id.as_str()));
    }

    fn push_alert(
        &mut self,
        level: QuotaAlertLevel,
        kind: QuotaAlertKind,
        account_id: &str,
        account_display: &str,
        model: Option<String>,
        message: String,
        reset_hint: Option<String>,
    ) {
        let alert = QuotaAlert {
            id: Uuid::new_v4().simple().to_string(),
            ts: now_unix_ts(),
            level,
            kind,
            account_id: account_id.to_string(),
            account_display: account_display.to_string(),
            model,
            message,
            reset_hint,
            acknowledged: false,
        };
        if self.alerts.len() >= MAX_QUOTA_ALERTS {
            self.alerts.pop_back();
        }
        self.alerts.push_front(alert);
    }

    /// Refresh expiry across all accounts; returns true if any cooldown/model expired and recovered.
    fn refresh_all(&mut self, now: Instant) -> bool {
        let mut recovered_events: Vec<(String, String, Option<String>)> = Vec::new();
        for acc in &mut self.accounts {
            let (acc_rec, model_recs) = acc.refresh_expiry(now);
            let id = acc.config.id.clone();
            let disp = acc.config.display_name();
            if acc_rec {
                recovered_events.push((id.clone(), disp.clone(), None));
            }
            for m in model_recs {
                recovered_events.push((id.clone(), disp.clone(), Some(m)));
            }
        }
        let changed = !recovered_events.is_empty();
        for (acc_id, disp, model_opt) in recovered_events {
            let msg = match &model_opt {
                Some(m) => format!("账号 {disp} 的模型 {m} 冷却已到期，自动恢复可用"),
                None => format!("账号 {disp} 冷却已到期，自动恢复可用"),
            };
            self.push_alert(
                QuotaAlertLevel::Info,
                QuotaAlertKind::Recovered,
                &acc_id,
                &disp,
                model_opt,
                msg,
                None,
            );
        }
        changed
    }
}

fn default_account_for(authuser: u32) -> AccountConfig {
    let letter = (b'A' + (authuser.min(25) as u8)) as char;
    AccountConfig {
        id: format!("u{authuser}"),
        label: format!("账号 {letter} (u/{authuser})"),
        authuser,
        app_url: None,
        email: None,
        plan_tier: None,
        enabled: true,
        priority: authuser,
    }
}

/// Thread-safe multi-account registry, persistence layer, and automatic A -> B relay scheduler.
pub struct AccountManager {
    path: PathBuf,
    default_cooldown_secs: u64,
    inner: Mutex<ManagerInner>,
    /// Strictly serializes atomic disk writes (lock order: `persist_lock` -> `inner`, never reversed)
    /// so concurrent mutations can never overwrite a newer in-memory state with an older snapshot.
    persist_lock: Mutex<()>,
}

impl AccountManager {
    #[cfg(test)]
    pub fn load_or_init(
        override_path: Option<PathBuf>,
        initial_authusers: &[u32],
        default_app_url: Option<&str>,
        auto_relay: bool,
        default_cooldown_secs: u64,
    ) -> Self {
        Self::load_or_init_with_overrides(
            override_path,
            initial_authusers,
            default_app_url,
            auto_relay,
            None,
            None,
            None,
            default_cooldown_secs,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn load_or_init_with_overrides(
        override_path: Option<PathBuf>,
        initial_authusers: &[u32],
        default_app_url: Option<&str>,
        default_auto_relay: bool,
        auto_relay_override: Option<bool>,
        strategy_override: Option<SchedulingStrategy>,
        patrol_override: Option<QuotaPatrolConfig>,
        default_cooldown_secs: u64,
    ) -> Self {
        let path = override_path.unwrap_or_else(default_accounts_path);
        let now = Instant::now();
        let now_ts = now_unix_ts();

        let persisted: Option<PersistedAccounts> = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<PersistedAccounts>(&raw).ok())
            .filter(|p| !p.accounts.is_empty());

        let mut accounts: Vec<AccountRuntime> = Vec::new();
        let mut active_id_opt: Option<String> = None;
        let mut effective_auto_relay = default_auto_relay;
        let mut effective_strategy = SchedulingStrategy::Relay;
        let mut effective_model_routes: HashMap<String, String> = HashMap::new();
        let mut effective_patrol = QuotaPatrolConfig::default();
        let mut restored_alerts: VecDeque<QuotaAlert> = VecDeque::new();

        if let Some(p) = persisted {
            active_id_opt = p.active_account_id;
            effective_auto_relay = p.auto_relay;
            effective_strategy = p.strategy;
            effective_model_routes = p.model_routes;
            effective_patrol = QuotaPatrolConfig {
                enabled: p.patrol.enabled,
                interval_secs: p
                    .patrol
                    .interval_secs
                    .clamp(MIN_PATROL_INTERVAL_SECS, MAX_PATROL_INTERVAL_SECS),
                only_when_idle: p.patrol.only_when_idle,
            };
            let mut runtime_states = p.runtime_states;
            for cfg in p.accounts {
                let id = cfg.id.clone();
                let mut rt = AccountRuntime::from_config(cfg);
                if let Some(st) = runtime_states.remove(&id) {
                    let _ = rt.restore_persisted_state(st, now, now_ts);
                }
                accounts.push(rt);
            }
            for alert in p.alerts.into_iter().take(MAX_QUOTA_ALERTS) {
                restored_alerts.push_back(alert);
            }
        }

        if let Some(val) = auto_relay_override {
            effective_auto_relay = val;
        }
        if let Some(strat) = strategy_override {
            effective_strategy = strat;
        }
        if let Some(mut pat) = patrol_override {
            pat.interval_secs = pat
                .interval_secs
                .clamp(MIN_PATROL_INTERVAL_SECS, MAX_PATROL_INTERVAL_SECS);
            effective_patrol = pat;
        }

        // Ensure any CLI-specified `--accounts 0,1,2` authusers are registered.
        for &u in initial_authusers {
            if !accounts.iter().any(|a| a.config.authuser == u) {
                accounts.push(AccountRuntime::from_config(default_account_for(u)));
            }
        }

        if accounts.is_empty() {
            let mut primary = default_account_for(0);
            if let Some(url) = default_app_url.filter(|s| !s.trim().is_empty()) {
                // Parse `/u/N/app` if present in explicit app_url.
                if let Some(idx) = extract_authuser_from_url(url) {
                    primary = default_account_for(idx);
                }
                primary.app_url = Some(url.trim_end_matches('/').to_string());
            }
            accounts.push(AccountRuntime::from_config(primary));
        }

        let active_id = active_id_opt.unwrap_or_else(|| accounts[0].config.id.clone());

        let mut inner = ManagerInner {
            accounts,
            active_id,
            auto_relay: effective_auto_relay,
            strategy: effective_strategy,
            model_routes: effective_model_routes,
            patrol: effective_patrol,
            alerts: restored_alerts,
            relay_count: 0,
        };
        inner.sort_accounts();
        inner.ensure_valid_active();
        inner.prune_stale_routes();

        let mgr = Self {
            path,
            default_cooldown_secs: default_cooldown_secs.max(60),
            inner: Mutex::new(inner),
            persist_lock: Mutex::new(()),
        };
        mgr.save_best_effort();
        mgr
    }

    pub fn config_path(&self) -> String {
        self.path.to_string_lossy().to_string()
    }

    pub fn auto_relay_enabled(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.auto_relay)
            .unwrap_or(true)
    }

    pub fn set_auto_relay(&self, enabled: bool) {
        if let Ok(mut g) = self.inner.lock() {
            g.auto_relay = enabled;
        }
        self.save_best_effort();
    }

    pub fn strategy(&self) -> SchedulingStrategy {
        self.inner
            .lock()
            .map(|g| g.strategy)
            .unwrap_or(SchedulingStrategy::Relay)
    }

    pub fn model_routes(&self) -> HashMap<String, String> {
        self.inner
            .lock()
            .map(|g| g.model_routes.clone())
            .unwrap_or_default()
    }

    pub fn update_scheduling(
        &self,
        strategy: SchedulingStrategy,
        auto_relay: Option<bool>,
        model_routes: Option<HashMap<String, String>>,
    ) -> Result<(SchedulingStrategy, bool, HashMap<String, String>), BridgeError> {
        let out = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(raw_routes) = model_routes {
                let valid_ids: std::collections::HashSet<&str> = g
                    .accounts
                    .iter()
                    .map(|a| a.config.id.as_str())
                    .collect();
                let mut cleaned = HashMap::new();
                for (model_id, acc_id) in raw_routes {
                    let m = model_id.trim();
                    let a = acc_id.trim();
                    if m.is_empty() || a.is_empty() {
                        continue;
                    }
                    if !valid_ids.contains(a) {
                        return Err(BridgeError::Other(anyhow::anyhow!(
                            "模型分流目标账号不存在: {a}"
                        )));
                    }
                    cleaned.insert(m.to_string(), a.to_string());
                }
                g.model_routes = cleaned;
            }
            g.strategy = strategy;
            if let Some(relay) = auto_relay {
                g.auto_relay = relay;
            }
            (g.strategy, g.auto_relay, g.model_routes.clone())
        };
        self.save_best_effort();
        Ok(out)
    }

    pub fn patrol_config(&self) -> QuotaPatrolConfig {
        self.inner
            .lock()
            .map(|g| g.patrol.clone())
            .unwrap_or_default()
    }

    pub fn set_patrol_config(
        &self,
        enabled: Option<bool>,
        interval_secs: Option<u64>,
        only_when_idle: Option<bool>,
    ) -> Result<QuotaPatrolConfig, BridgeError> {
        if let Some(secs) = interval_secs {
            if !(MIN_PATROL_INTERVAL_SECS..=MAX_PATROL_INTERVAL_SECS).contains(&secs) {
                return Err(BridgeError::Other(anyhow::anyhow!(
                    "巡检间隔须在 {}~{} 秒之间，当前收到 {} 秒",
                    MIN_PATROL_INTERVAL_SECS,
                    MAX_PATROL_INTERVAL_SECS,
                    secs
                )));
            }
        }
        let cfg = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(v) = enabled {
                g.patrol.enabled = v;
            }
            if let Some(secs) = interval_secs {
                g.patrol.interval_secs = secs;
            }
            if let Some(idle) = only_when_idle {
                g.patrol.only_when_idle = idle;
            }
            g.patrol.clone()
        };
        self.save_best_effort();
        Ok(cfg)
    }

    pub fn list_alerts(&self) -> Vec<QuotaAlert> {
        let now = Instant::now();
        let (alerts, changed) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let changed = g.refresh_all(now);
            (g.alerts.iter().cloned().collect::<Vec<_>>(), changed)
        };
        if changed {
            self.save_best_effort();
        }
        alerts
    }

    pub fn alert_counts(&self) -> (usize, usize) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let total = g.alerts.len();
        let unack = g.alerts.iter().filter(|a| !a.acknowledged).count();
        (total, unack)
    }

    pub fn ack_alerts(&self, alert_id: Option<&str>) -> usize {
        let count = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut acked = 0usize;
            for a in &mut g.alerts {
                if alert_id.is_some_and(|id| a.id != id) {
                    continue;
                }
                if !a.acknowledged {
                    a.acknowledged = true;
                    acked += 1;
                }
            }
            acked
        };
        if count > 0 {
            self.save_best_effort();
        }
        count
    }

    pub fn record_patrol_error_alert(&self, account_id: &str, message: &str) {
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let disp = g
                .accounts
                .iter()
                .find(|a| a.config.id == account_id)
                .map(|a| a.config.display_name())
                .unwrap_or_else(|| account_id.to_string());
            g.push_alert(
                QuotaAlertLevel::Warn,
                QuotaAlertKind::PatrolError,
                account_id,
                &disp,
                None,
                format!("账号 {disp} 巡检探测失败：{message}"),
                None,
            );
        }
        self.save_best_effort();
    }

    pub fn begin_in_flight(self: &Arc<Self>, account_id: &str) -> AccountInFlightGuard {
        if let Ok(mut g) = self.inner.lock() {
            if let Some(acc) = g.accounts.iter_mut().find(|a| a.config.id == account_id) {
                acc.in_flight = acc.in_flight.saturating_add(1);
            }
        }
        AccountInFlightGuard {
            manager: Arc::clone(self),
            account_id: account_id.to_string(),
        }
    }

    fn end_in_flight(&self, account_id: &str) {
        if let Ok(mut g) = self.inner.lock() {
            if let Some(acc) = g.accounts.iter_mut().find(|a| a.config.id == account_id) {
                acc.in_flight = acc.in_flight.saturating_sub(1);
            }
        }
    }

    pub fn relay_count(&self) -> u64 {
        self.inner.lock().map(|g| g.relay_count).unwrap_or(0)
    }

    pub fn active_target(&self) -> AccountTarget {
        let now = Instant::now();
        let (target, changed) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let changed = g.refresh_all(now);
            g.ensure_valid_active();
            let target = g
                .accounts
                .iter()
                .find(|a| a.config.id == g.active_id)
                .unwrap_or(&g.accounts[0])
                .to_target();
            (target, changed)
        };
        if changed {
            self.save_best_effort();
        }
        target
    }

    pub fn get_target(&self, account_id: &str) -> Option<AccountTarget> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.accounts
            .iter()
            .find(|a| a.config.id == account_id)
            .map(AccountRuntime::to_target)
    }

    pub fn list_snapshots(&self) -> Vec<AccountSnapshot> {
        let now = Instant::now();
        let (snaps, changed) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let changed = g.refresh_all(now);
            g.ensure_valid_active();
            let active_id = g.active_id.clone();
            let snaps = g
                .accounts
                .iter()
                .map(|a| a.to_snapshot(&active_id, now))
                .collect();
            (snaps, changed)
        };
        if changed {
            self.save_best_effort();
        }
        snaps
    }

    /// Select the best available account for a request according to the active `SchedulingStrategy`:
    /// 1. Explicit `preferred_id` if available and not excluded.
    /// 2. `Relay`: active account first, then rotate A -> B -> C if `auto_relay` is enabled.
    /// 3. `ModelRouting`: configured `model_routes[model]` first (fallback to `"*"` / active), then relay if enabled.
    /// 4. `LoadBalance`: least `(in_flight, lb_dispatches, priority, authuser)` among available accounts.
    pub fn select_for_request(
        &self,
        model: &str,
        preferred_id: Option<&str>,
        exclude_ids: &[String],
    ) -> Option<AccountTarget> {
        let now = Instant::now();
        let (chosen, should_save) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut changed = g.refresh_all(now);
            g.ensure_valid_active();

            let is_excluded = |id: &str| exclude_ids.iter().any(|x| x == id);

            if let Some(pref) = preferred_id.filter(|s| !s.trim().is_empty()) {
                if !is_excluded(pref) {
                    if let Some(acc) = g
                        .accounts
                        .iter()
                        .find(|a| a.config.id == pref && a.is_available_for_model(model, now))
                    {
                        let target = acc.to_target();
                        return Some(target);
                    }
                }
            }

            let target = match g.strategy {
                SchedulingStrategy::Relay => {
                    if let Some(acc) = g.accounts.iter().find(|a| {
                        a.config.id == g.active_id
                            && !is_excluded(&a.config.id)
                            && a.is_available_for_model(model, now)
                    }) {
                        Some(acc.to_target())
                    } else if !g.auto_relay {
                        None
                    } else {
                        let active_idx = g
                            .accounts
                            .iter()
                            .position(|a| a.config.id == g.active_id)
                            .unwrap_or(0);
                        let len = g.accounts.len();
                        let mut found = None;
                        for offset in 1..=len {
                            let idx = (active_idx + offset) % len;
                            let acc = &g.accounts[idx];
                            if !is_excluded(&acc.config.id) && acc.is_available_for_model(model, now)
                            {
                                let target = acc.to_target();
                                if g.active_id != target.id {
                                    info!(
                                        "Auto-relaying active account: {} -> {} (for model={model})",
                                        g.active_id, target.id
                                    );
                                    g.active_id = target.id.clone();
                                    g.relay_count += 1;
                                    changed = true;
                                }
                                found = Some(target);
                                break;
                            }
                        }
                        found
                    }
                }
                SchedulingStrategy::ModelRouting => {
                    let routed_id = g
                        .model_routes
                        .get(model)
                        .or_else(|| g.model_routes.get("*"))
                        .cloned();
                    let primary_id = routed_id.as_deref().unwrap_or(g.active_id.as_str());
                    if let Some(acc) = g.accounts.iter().find(|a| {
                        a.config.id == primary_id
                            && !is_excluded(&a.config.id)
                            && a.is_available_for_model(model, now)
                    }) {
                        Some(acc.to_target())
                    } else if !g.auto_relay {
                        None
                    } else {
                        let start_idx = g
                            .accounts
                            .iter()
                            .position(|a| a.config.id == primary_id)
                            .unwrap_or(0);
                        let len = g.accounts.len();
                        let mut found = None;
                        for offset in 1..=len {
                            let idx = (start_idx + offset) % len;
                            let acc = &g.accounts[idx];
                            if !is_excluded(&acc.config.id) && acc.is_available_for_model(model, now)
                            {
                                let target = acc.to_target();
                                if target.id != primary_id {
                                    info!(
                                        "Model-routing fallback for model={model}: {} -> {}",
                                        primary_id, target.id
                                    );
                                    g.relay_count += 1;
                                }
                                found = Some(target);
                                break;
                            }
                        }
                        found
                    }
                }
                SchedulingStrategy::LoadBalance => {
                    if !g.auto_relay && !exclude_ids.is_empty() {
                        None
                    } else {
                        let best_idx = g
                            .accounts
                            .iter()
                            .enumerate()
                            .filter(|(_, a)| {
                                !is_excluded(&a.config.id) && a.is_available_for_model(model, now)
                            })
                            .min_by_key(|(_, a)| {
                                (
                                    a.in_flight,
                                    a.lb_dispatches,
                                    a.config.priority,
                                    a.config.authuser,
                                )
                            })
                            .map(|(i, _)| i);
                        if let Some(idx) = best_idx {
                            g.accounts[idx].lb_dispatches =
                                g.accounts[idx].lb_dispatches.saturating_add(1);
                            if !exclude_ids.is_empty() {
                                g.relay_count += 1;
                            }
                            Some(g.accounts[idx].to_target())
                        } else {
                            None
                        }
                    }
                }
            };
            (target, changed)
        };
        if should_save {
            self.save_best_effort();
        }
        chosen
    }

    pub fn switch_active(&self, account_id: &str) -> Result<AccountSnapshot, BridgeError> {
        let now = Instant::now();
        let snap = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.refresh_all(now);
            let idx = g
                .accounts
                .iter()
                .position(|a| a.config.id == account_id)
                .ok_or_else(|| {
                    BridgeError::Other(anyhow::anyhow!("Account not found: {account_id}"))
                })?;
            if !g.accounts[idx].config.enabled {
                g.accounts[idx].config.enabled = true;
                if g.accounts[idx].status == AccountStatus::Disabled {
                    g.accounts[idx].status = AccountStatus::Ready;
                }
            }
            g.active_id = account_id.to_string();
            info!("Manually switched active Gemini account to '{account_id}'");
            g.accounts[idx].to_snapshot(account_id, now)
        };
        self.save_best_effort();
        Ok(snap)
    }

    /// Mark an account (or specific model on that account) as quota-exhausted / cooling down
    /// and promote the next ready account if auto-relay is enabled.
    ///
    /// - When `model` is empty or `"gemini-web-auto"`, sets account-wide `cooldown_until` (`Exhausted`).
    /// - When `model` is a specific model ID, records per-model `exhausted_models[model]` (`Cooldown`)
    ///   without blocking other healthy models on the same account.
    pub fn mark_quota_exhausted(
        &self,
        account_id: &str,
        model: &str,
        reason: &str,
        reset_hint: Option<String>,
        cooldown_secs: u64,
    ) -> Option<AccountTarget> {
        let now = Instant::now();
        let secs = if cooldown_secs > 0 {
            cooldown_secs
        } else {
            self.default_cooldown_secs
        };
        let until = now + Duration::from_secs(secs);
        let until_ts = now_unix_ts().saturating_add(secs);
        let is_model_specific = !model.trim().is_empty() && model != "gemini-web-auto";

        let next_target = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut alert_disp: Option<String> = None;
            if let Some(acc) = g.accounts.iter_mut().find(|a| a.config.id == account_id) {
                alert_disp = Some(acc.config.display_name());
                acc.reset_hint = reset_hint.clone();
                acc.last_error = Some(reason.to_string());
                if is_model_specific {
                    acc.exhausted_models.insert(
                        model.to_string(),
                        ExhaustedModelEntry {
                            until,
                            until_ts,
                            reset_hint: reset_hint.clone(),
                        },
                    );
                    if acc.status == AccountStatus::Ready {
                        acc.status = AccountStatus::Cooldown;
                    }
                } else {
                    acc.status = AccountStatus::Exhausted;
                    acc.cooldown_until = Some(until);
                    acc.cooldown_until_ts = Some(until_ts);
                }
            }

            if let Some(disp) = alert_disp {
                if is_model_specific {
                    g.push_alert(
                        QuotaAlertLevel::Warn,
                        QuotaAlertKind::ModelLimited,
                        account_id,
                        &disp,
                        Some(model.to_string()),
                        format!("账号 {disp} 的模型 {model} 触发限额冷却（{secs}s）：{reason}"),
                        reset_hint.clone(),
                    );
                } else {
                    g.push_alert(
                        QuotaAlertLevel::Error,
                        QuotaAlertKind::Exhausted,
                        account_id,
                        &disp,
                        None,
                        format!("账号 {disp} 配额已耗尽，进入冷却（{secs}s）：{reason}"),
                        reset_hint.clone(),
                    );
                }
            }

            if !g.auto_relay {
                None
            } else {
                let cur_idx = g
                    .accounts
                    .iter()
                    .position(|a| a.config.id == account_id)
                    .unwrap_or(0);
                let len = g.accounts.len();
                let mut promoted = None;
                for offset in 1..len {
                    let idx = (cur_idx + offset) % len;
                    let cand = &g.accounts[idx];
                    if cand.config.id != account_id && cand.is_available_for_model(model, now) {
                        let target = cand.to_target();
                        info!(
                            "Quota exhausted on '{}' (model={model}, cooldown={}s); relaying to '{}'",
                            account_id, secs, target.id
                        );
                        if g.strategy == SchedulingStrategy::Relay {
                            g.active_id = target.id.clone();
                        }
                        g.relay_count += 1;
                        promoted = Some(target);
                        break;
                    }
                }
                promoted
            }
        };

        self.save_best_effort();
        next_target
    }

    pub fn mark_login_required(&self, account_id: &str, reason: &str) -> Option<AccountTarget> {
        let now = Instant::now();
        let next_target = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut newly_flagged: Option<String> = None;
            if let Some(acc) = g.accounts.iter_mut().find(|a| a.config.id == account_id) {
                if acc.status != AccountStatus::LoginRequired {
                    newly_flagged = Some(acc.config.display_name());
                }
                acc.status = AccountStatus::LoginRequired;
                acc.last_error = Some(reason.to_string());
            }
            if let Some(disp) = newly_flagged {
                g.push_alert(
                    QuotaAlertLevel::Error,
                    QuotaAlertKind::LoginRequired,
                    account_id,
                    &disp,
                    None,
                    format!("账号 {disp} 登录态失效，需要重新登录：{reason}"),
                    None,
                );
            }
            if !g.auto_relay {
                None
            } else {
                let cur_idx = g
                    .accounts
                    .iter()
                    .position(|a| a.config.id == account_id)
                    .unwrap_or(0);
                let len = g.accounts.len();
                let mut promoted = None;
                for offset in 1..len {
                    let idx = (cur_idx + offset) % len;
                    let cand = &g.accounts[idx];
                    if cand.config.id != account_id
                        && cand.is_available_for_model("gemini-web-auto", now)
                    {
                        let target = cand.to_target();
                        warn!(
                            "Account '{}' requires login; relaying active account to '{}'",
                            account_id, target.id
                        );
                        if g.strategy == SchedulingStrategy::Relay {
                            g.active_id = target.id.clone();
                        }
                        g.relay_count += 1;
                        promoted = Some(target);
                        break;
                    }
                }
                promoted
            }
        };
        self.save_best_effort();
        next_target
    }

    pub fn record_usage(&self, account_id: &str, ok: bool, input_tokens: u64, output_tokens: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(acc) = g.accounts.iter_mut().find(|a| a.config.id == account_id) {
            acc.requests += 1;
            if ok {
                acc.input_tokens = acc.input_tokens.saturating_add(input_tokens);
                acc.output_tokens = acc.output_tokens.saturating_add(output_tokens);
                if acc.status == AccountStatus::LoginRequired {
                    acc.status = AccountStatus::Ready;
                }
            } else {
                acc.errors += 1;
            }
        }
    }

    pub fn update_identity(
        &self,
        account_id: &str,
        email: Option<String>,
        plan_tier: Option<String>,
    ) {
        let mut changed = false;
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(acc) = g.accounts.iter_mut().find(|a| a.config.id == account_id) {
                if let Some(e) = email.filter(|s| !s.trim().is_empty()) {
                    if acc.config.email.as_deref() != Some(e.as_str()) {
                        acc.config.email = Some(e);
                        changed = true;
                    }
                }
                if let Some(tier) = plan_tier.filter(|s| !s.trim().is_empty()) {
                    if acc.config.plan_tier.as_deref() != Some(tier.as_str()) {
                        acc.config.plan_tier = Some(tier);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.save_best_effort();
        }
    }

    /// Apply a fresh quota probe report, detecting quota exhaustion, per-model limits,
    /// login-required transitions, and automatic quota recovery with structured alerts.
    pub fn update_quota_report(&self, account_id: &str, report: AccountQuotaReport) {
        let now = Instant::now();
        let now_ts = now_unix_ts();
        let default_cd = self.default_cooldown_secs;

        let mut pending_alerts: Vec<(
            QuotaAlertLevel,
            QuotaAlertKind,
            String,
            String,
            Option<String>,
            String,
            Option<String>,
        )> = Vec::new();

        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let _ = g.refresh_all(now);

            if let Some(acc) = g.accounts.iter_mut().find(|a| a.config.id == account_id) {
                if let Some(ref e) = report.email {
                    if !e.is_empty() && acc.config.email.as_deref() != Some(e.as_str()) {
                        acc.config.email = Some(e.clone());
                    }
                }
                if let Some(ref tier) = report.plan_tier {
                    if !tier.is_empty() && acc.config.plan_tier.as_deref() != Some(tier.as_str()) {
                        acc.config.plan_tier = Some(tier.clone());
                    }
                }

                let disp = acc.config.display_name();
                let prev_status = acc.status;
                let had_account_cd = acc.cooldown_until.is_some_and(|u| u > now);

                if !report.logged_in {
                    acc.status = AccountStatus::LoginRequired;
                    if prev_status != AccountStatus::LoginRequired {
                        let reason = report
                            .banners
                            .first()
                            .cloned()
                            .unwrap_or_else(|| "检测到未登录状态".to_string());
                        acc.last_error = Some(reason.clone());
                        pending_alerts.push((
                            QuotaAlertLevel::Error,
                            QuotaAlertKind::LoginRequired,
                            account_id.to_string(),
                            disp.clone(),
                            None,
                            format!("账号 {disp} 巡检发现未登录：{reason}"),
                            None,
                        ));
                    }
                } else {
                    if prev_status == AccountStatus::LoginRequired {
                        acc.last_error = None;
                        pending_alerts.push((
                            QuotaAlertLevel::Info,
                            QuotaAlertKind::Recovered,
                            account_id.to_string(),
                            disp.clone(),
                            None,
                            format!("账号 {disp} 登录状态已恢复正常"),
                            None,
                        ));
                    }

                    let pre_report_exhausted: std::collections::HashSet<String> = acc
                        .exhausted_models
                        .iter()
                        .filter(|(_, e)| e.until > now)
                        .map(|(k, _)| k.clone())
                        .collect();

                    let has_available_model = report.models.iter().any(|m| m.status == "available");
                    let limited_model_ids: Vec<String> = report
                        .models
                        .iter()
                        .filter(|m| {
                            (m.status == "limited" || m.status == "disabled")
                                && !m.model_id.trim().is_empty()
                                && m.model_id != "unknown"
                        })
                        .map(|m| m.model_id.clone())
                        .collect();

                    // 1. Classify quota banners: model-specific banners only restrict the target model(s)
                    //    instead of blocking other healthy models on the same account.
                    let mut account_wide_banner_hit: Option<(String, Option<String>, u64)> = None;
                    let mut banner_limited_models: Vec<(String, String, Option<String>, u64)> =
                        Vec::new();
                    for b in &report.banners {
                        let Some((summary, hint, secs)) = detect_quota_exhaustion(b) else {
                            continue;
                        };
                        if let Some(target_model) = detect_banner_target_model(b, &report) {
                            banner_limited_models.push((target_model, summary, hint, secs));
                        } else if has_available_model && !limited_model_ids.is_empty() {
                            for m_id in &limited_model_ids {
                                banner_limited_models.push((
                                    m_id.clone(),
                                    summary.clone(),
                                    hint.clone(),
                                    secs,
                                ));
                            }
                        } else if account_wide_banner_hit.is_none() {
                            account_wide_banner_hit = Some((summary, hint, secs));
                        }
                    }

                    let mut banner_limited_set: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    for (model_id, summary, hint, secs) in banner_limited_models {
                        banner_limited_set.insert(model_id.clone());
                        let cd_secs = if secs > 0 { secs } else { default_cd };
                        let was_limited = acc
                            .exhausted_models
                            .get(&model_id)
                            .is_some_and(|e| e.until > now);
                        let eff_hint = hint.or_else(|| report.reset_hint.clone());
                        let new_until = now + Duration::from_secs(cd_secs);
                        let new_until_ts = now_ts.saturating_add(cd_secs);
                        acc.exhausted_models
                            .entry(model_id.clone())
                            .and_modify(|existing| {
                                if new_until > existing.until {
                                    existing.until = new_until;
                                    existing.until_ts = new_until_ts;
                                }
                                if eff_hint.is_some() {
                                    existing.reset_hint = eff_hint.clone();
                                }
                            })
                            .or_insert(ExhaustedModelEntry {
                                until: new_until,
                                until_ts: new_until_ts,
                                reset_hint: eff_hint.clone(),
                            });
                        if eff_hint.is_some() {
                            acc.reset_hint = eff_hint.clone();
                        }
                        acc.last_error = Some(summary.clone());
                        if !was_limited {
                            pending_alerts.push((
                                QuotaAlertLevel::Warn,
                                QuotaAlertKind::ModelLimited,
                                account_id.to_string(),
                                disp.clone(),
                                Some(model_id.clone()),
                                format!(
                                    "账号 {disp} 的模型 {model_id} 巡检发现受限（冷却 {cd_secs}s）：{summary}"
                                ),
                                eff_hint,
                            ));
                        }
                    }

                    let mut report_limited_set = banner_limited_set.clone();
                    for m_id in &limited_model_ids {
                        report_limited_set.insert(m_id.clone());
                    }

                    let has_unrestricted_available_model = report.models.iter().any(|m| {
                        m.status == "available" && !report_limited_set.contains(&m.model_id)
                    });

                    if let Some((summary, hint, secs)) = account_wide_banner_hit {
                        let cd_secs = if secs > 0 { secs } else { default_cd };
                        acc.status = AccountStatus::Exhausted;
                        acc.cooldown_until = Some(now + Duration::from_secs(cd_secs));
                        acc.cooldown_until_ts = Some(now_ts.saturating_add(cd_secs));
                        acc.reset_hint = hint.clone().or_else(|| report.reset_hint.clone());
                        acc.last_error = Some(summary.clone());
                        if !had_account_cd {
                            pending_alerts.push((
                                QuotaAlertLevel::Error,
                                QuotaAlertKind::Exhausted,
                                account_id.to_string(),
                                disp.clone(),
                                None,
                                format!("账号 {disp} 巡检发现配额耗尽（冷却 {cd_secs}s）：{summary}"),
                                acc.reset_hint.clone(),
                            ));
                        }
                    } else if had_account_cd && has_unrestricted_available_model {
                        // Only clear unexpired account-wide cooldown when probe positively confirms
                        // at least one unrestricted available model in an expanded picker without limit banners.
                        acc.cooldown_until = None;
                        acc.cooldown_until_ts = None;
                        acc.last_error = None;
                        pending_alerts.push((
                            QuotaAlertLevel::Info,
                            QuotaAlertKind::Recovered,
                            account_id.to_string(),
                            disp.clone(),
                            None,
                            format!("账号 {disp} 巡检确认账号级配额已恢复可用"),
                            None,
                        ));
                    }

                    // 2. Check per-model limit / recovery transitions (ignore `unknown` entries;
                    //    never let an `available` entry override a banner or `limited`/`disabled`
                    //    entry for the same model_id in the same report regardless of order).
                    let mut processed_limited_in_report = banner_limited_set.clone();
                    for m in &report.models {
                        if m.model_id == "unknown"
                            || m.model_id == "gemini-web-auto"
                            || m.model_id.trim().is_empty()
                        {
                            continue;
                        }
                        if m.status == "limited" || m.status == "disabled" {
                            let parsed = m.note.as_deref().and_then(detect_quota_exhaustion);
                            let (parsed_hint, secs, has_explicit_time) = match parsed {
                                Some((_, h, s)) => (
                                    h.clone(),
                                    if s > 0 { s } else { default_cd },
                                    h.is_some(),
                                ),
                                None => (m.note.clone(), default_cd, false),
                            };
                            let new_until = now + Duration::from_secs(secs);
                            let new_until_ts = now_ts.saturating_add(secs);
                            if processed_limited_in_report.contains(&m.model_id) {
                                // Already marked limited by a banner or earlier entry in this same report:
                                // preserve longer cooldown and existing reset hint; only extend if longer
                                // (and require explicit timing when upgrading a banner limit).
                                if let Some(existing) = acc.exhausted_models.get_mut(&m.model_id) {
                                    let allow_extend =
                                        !banner_limited_set.contains(&m.model_id) || has_explicit_time;
                                    if allow_extend && new_until > existing.until {
                                        existing.until = new_until;
                                        existing.until_ts = new_until_ts;
                                    }
                                    if existing.reset_hint.is_none() && parsed_hint.is_some() {
                                        existing.reset_hint = parsed_hint;
                                    }
                                }
                                continue;
                            }
                            processed_limited_in_report.insert(m.model_id.clone());
                            let was_limited = pre_report_exhausted.contains(&m.model_id);
                            acc.exhausted_models
                                .entry(m.model_id.clone())
                                .and_modify(|existing| {
                                    if has_explicit_time || new_until > existing.until {
                                        existing.until = new_until;
                                        existing.until_ts = new_until_ts;
                                    }
                                    if parsed_hint.is_some()
                                        && (has_explicit_time || existing.reset_hint.is_none())
                                    {
                                        existing.reset_hint = parsed_hint.clone();
                                    }
                                })
                                .or_insert(ExhaustedModelEntry {
                                    until: new_until,
                                    until_ts: new_until_ts,
                                    reset_hint: parsed_hint.clone(),
                                });
                            if !was_limited {
                                pending_alerts.push((
                                    QuotaAlertLevel::Warn,
                                    QuotaAlertKind::ModelLimited,
                                    account_id.to_string(),
                                    disp.clone(),
                                    Some(m.model_id.clone()),
                                    format!(
                                        "账号 {disp} 的模型 {} 巡检发现受限（冷却 {secs}s）",
                                        m.model_id
                                    ),
                                    parsed_hint,
                                ));
                            }
                        } else if m.status == "available" {
                            if report_limited_set.contains(&m.model_id) {
                                // Contradictory evidence in same report: banner or another menu entry
                                // explicitly limits this model, so keep the restriction and do not emit
                                // a bogus recovery alert regardless of entry order.
                                continue;
                            }
                            if acc.exhausted_models.remove(&m.model_id).is_some() {
                                pending_alerts.push((
                                    QuotaAlertLevel::Info,
                                    QuotaAlertKind::Recovered,
                                    account_id.to_string(),
                                    disp.clone(),
                                    Some(m.model_id.clone()),
                                    format!(
                                        "账号 {disp} 的模型 {} 巡检确认配额已恢复可用",
                                        m.model_id
                                    ),
                                    None,
                                ));
                            }
                        }
                    }

                    // 3. Recompute account status cleanly
                    if !acc.config.enabled {
                        acc.status = AccountStatus::Disabled;
                    } else if acc.cooldown_until.is_some_and(|u| u > now) {
                        acc.status = AccountStatus::Exhausted;
                    } else if !acc.exhausted_models.is_empty() {
                        acc.status = AccountStatus::Cooldown;
                    } else {
                        acc.status = AccountStatus::Ready;
                        acc.reset_hint = report.reset_hint.clone();
                    }
                }

                if let Some(ref hint) = report.reset_hint {
                    acc.reset_hint = Some(hint.clone());
                }
                acc.quota_report = Some(report);
            }

            for (lvl, kind, aid, disp, model, msg, hint) in pending_alerts {
                g.push_alert(lvl, kind, &aid, &disp, model, msg, hint);
            }
        }

        self.save_best_effort();
    }

    pub fn upsert_account(&self, cfg: AccountConfig) -> AccountSnapshot {
        let now = Instant::now();
        let snap = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = g.accounts.iter_mut().find(|a| a.config.id == cfg.id) {
                existing.config.label = cfg.label;
                existing.config.authuser = cfg.authuser;
                existing.config.app_url = cfg.app_url;
                if cfg.email.is_some() {
                    existing.config.email = cfg.email;
                }
                if cfg.plan_tier.is_some() {
                    existing.config.plan_tier = cfg.plan_tier;
                }
                existing.config.enabled = cfg.enabled;
                existing.config.priority = cfg.priority;
                existing.refresh_expiry(now);
            } else {
                g.accounts.push(AccountRuntime::from_config(cfg.clone()));
            }
            g.sort_accounts();
            g.ensure_valid_active();
            let active_id = g.active_id.clone();
            g.accounts
                .iter()
                .find(|a| a.config.id == cfg.id)
                .unwrap()
                .to_snapshot(&active_id, now)
        };
        self.save_best_effort();
        snap
    }

    pub fn remove_account(&self, account_id: &str) -> Result<bool, BridgeError> {
        let removed = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.accounts.len() <= 1 {
                return Err(BridgeError::Other(anyhow::anyhow!(
                    "至少需要保留一个账号，无法删除最后一个账号"
                )));
            }
            let before = g.accounts.len();
            g.accounts.retain(|a| a.config.id != account_id);
            g.ensure_valid_active();
            g.prune_stale_routes();
            g.accounts.len() < before
        };
        if removed {
            self.save_best_effort();
        }
        Ok(removed)
    }

    pub fn reset_quota(&self, account_id: Option<&str>) -> usize {
        let mut reset_count = 0usize;
        let mut recovered_names: Vec<(String, String)> = Vec::new();
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for acc in &mut g.accounts {
                if account_id.is_some_and(|id| acc.config.id != id) {
                    continue;
                }
                let was_restricted = acc.cooldown_until.is_some()
                    || !acc.exhausted_models.is_empty()
                    || matches!(
                        acc.status,
                        AccountStatus::Cooldown
                            | AccountStatus::Exhausted
                            | AccountStatus::LoginRequired
                    );
                acc.cooldown_until = None;
                acc.cooldown_until_ts = None;
                acc.exhausted_models.clear();
                acc.reset_hint = None;
                acc.last_error = None;
                acc.status = if acc.config.enabled {
                    AccountStatus::Ready
                } else {
                    AccountStatus::Disabled
                };
                if was_restricted {
                    recovered_names.push((acc.config.id.clone(), acc.config.display_name()));
                }
                reset_count += 1;
            }
            for (aid, disp) in recovered_names {
                g.push_alert(
                    QuotaAlertLevel::Info,
                    QuotaAlertKind::Recovered,
                    &aid,
                    &disp,
                    None,
                    format!("已手动重置账号 {disp} 的冷却与受限模型状态"),
                    None,
                );
            }
        }
        if reset_count > 0 {
            self.save_best_effort();
        }
        reset_count
    }

    pub fn earliest_reset_summary(&self) -> String {
        let now = Instant::now();
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut parts = Vec::new();
        for acc in &g.accounts {
            let rem = acc
                .cooldown_until
                .map(|u| u.saturating_duration_since(now).as_secs())
                .unwrap_or(0);
            let hint = acc
                .reset_hint
                .as_deref()
                .map(|h| format!(" ({h})"))
                .unwrap_or_default();
            parts.push(format!(
                "{}: {:?} rem={}s{}",
                acc.config.display_name(),
                acc.status,
                rem,
                hint
            ));
        }
        parts.join("; ")
    }

    fn save_best_effort(&self) {
        let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let payload = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut runtime_states = HashMap::new();
            for acc in &g.accounts {
                runtime_states.insert(acc.config.id.clone(), acc.to_persisted_state(now));
            }
            PersistedAccounts {
                version: CURRENT_SCHEMA_VERSION,
                active_account_id: Some(g.active_id.clone()),
                auto_relay: g.auto_relay,
                strategy: g.strategy,
                model_routes: g.model_routes.clone(),
                patrol: g.patrol.clone(),
                accounts: g.accounts.iter().map(|a| a.config.clone()).collect(),
                runtime_states,
                alerts: g
                    .alerts
                    .iter()
                    .take(MAX_PERSISTED_QUOTA_ALERTS)
                    .cloned()
                    .collect(),
            }
        };
        let Ok(json_str) = serde_json::to_string_pretty(&payload) else {
            return;
        };
        if let Err(err) = atomic_write_file(&self.path, json_str.as_bytes()) {
            warn!("Failed to atomically persist accounts state to {}: {err}", self.path.display());
        }
    }
}

fn map_text_to_model_id(text: &str) -> Option<&'static str> {
    let low = text.to_ascii_lowercase();
    if low.contains("carbon") || low.contains("ultra") {
        return Some("gemini-4-carbon");
    }
    if low.contains("hydrogen") || text.contains('氢') {
        return Some("gemini-4-hydrogen");
    }
    if low.contains("neon")
        || low.contains("thinking")
        || low.contains("gemini pro")
        || low.contains("for pro")
        || low.contains("2.5 pro")
        || low.contains("3 pro")
        || low.contains("pro ")
        || low.ends_with(" pro")
        || text.contains("思考")
    {
        return Some("gemini-4-neon");
    }
    if low.contains("helium")
        || low.contains("flash")
        || low.contains("fast")
        || text.contains("快速")
        || text.contains('氦')
    {
        return Some("gemini-4-helium");
    }
    None
}

/// Determine whether a quota banner targets a specific model rather than the entire account.
fn detect_banner_target_model(banner: &str, report: &AccountQuotaReport) -> Option<String> {
    if let Some(id) = map_text_to_model_id(banner) {
        return Some(id.to_string());
    }
    let low = banner.to_ascii_lowercase();
    let mentions_this_model = banner.contains("此模型")
        || banner.contains("该模型")
        || low.contains("this model")
        || low.contains("selected model")
        || low.contains("current model");
    if mentions_this_model {
        if let Some(ref active) = report.active_model {
            if let Some(id) = map_text_to_model_id(active) {
                return Some(id.to_string());
            }
        }
        if let Some(lim) = report.models.iter().find(|m| {
            (m.status == "limited" || m.status == "disabled")
                && !m.model_id.trim().is_empty()
                && m.model_id != "unknown"
                && m.model_id != "gemini-web-auto"
        }) {
            return Some(lim.model_id.clone());
        }
    }
    None
}

pub fn extract_authuser_from_url(url: &str) -> Option<u32> {
    let idx = url.find("/u/")?;
    let rest = &url[idx + 3..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().ok()
}

/// Detect Gemini Web quota/rate-limit signals from page text or banners and parse a best-effort cooldown.
pub fn detect_quota_exhaustion(text: &str) -> Option<(String, Option<String>, u64)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();

    let hit_en = [
        "you've reached your limit",
        "you have reached your limit",
        "reached your usage limit",
        "usage limit reached",
        "limit reached",
        "too many requests",
        "quota exceeded",
        "temporarily reached your limit",
        "out of messages",
        "upgrade to continue",
        "try again after",
    ]
    .iter()
    .any(|kw| low.contains(kw));

    let hit_zh = [
        "已达到上限",
        "已达上限",
        "已达使用上限",
        "达到使用上限",
        "用量已达上限",
        "配额已用完",
        "超出限额",
        "请求过于频繁",
        "已达到此模型的上限",
        "升级以继续",
    ]
    .iter()
    .any(|kw| trimmed.contains(kw));

    if !hit_en && !hit_zh {
        return None;
    }

    let (hint, secs) = parse_reset_hint(trimmed);
    let summary: String = trimmed.chars().take(180).collect();
    Some((summary, hint, secs))
}

fn parse_reset_hint(text: &str) -> (Option<String>, u64) {
    let low = text.to_ascii_lowercase();
    // Look for "in N hours" / "N 小时后"
    if let Some(n) = extract_number_before(&low, &["hours", "hour", "hrs", "hr", "小时"]) {
        let secs = (n.clamp(1, 24) * 3600) as u64;
        return (Some(format!("约 {n} 小时后重置")), secs);
    }
    if let Some(n) = extract_number_before(&low, &["minutes", "minute", "mins", "min", "分钟"]) {
        let secs = (n.clamp(1, 180) * 60) as u64;
        return (Some(format!("约 {n} 分钟后重置")), secs);
    }
    // Look for explicit clock time like "18:30" or "2:00 PM"
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != ':');
        if cleaned.contains(':') && cleaned.len() >= 4 && cleaned.len() <= 5 {
            let mut parts = cleaned.split(':');
            if let (Some(h), Some(m)) = (parts.next(), parts.next()) {
                if h.parse::<u32>().is_ok_and(|v| v <= 23)
                    && m.parse::<u32>().is_ok_and(|v| v <= 59)
                {
                    return (Some(format!("预计 {cleaned} 重置")), 1800);
                }
            }
        }
    }
    if low.contains("tomorrow") || text.contains("明天") {
        return (Some("预计明天重置".into()), 3600 * 6);
    }
    (None, 1800)
}

fn extract_number_before(text: &str, units: &[&str]) -> Option<u32> {
    for unit in units {
        if let Some(pos) = text.find(unit) {
            let prefix = text[..pos].trim_end();
            let digits: String = prefix
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if let Ok(n) = digits.parse::<u32>() {
                if n > 0 {
                    return Some(n);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn account_a_exhausted_relays_to_b_and_c() {
        let tmp = std::env::temp_dir().join(format!("gb_acc_test_{}.json", Uuid::new_v4().simple()));
        let mgr = AccountManager::load_or_init(Some(tmp.clone()), &[0, 1, 2], None, true, 600);

        let a = mgr.select_for_request("gemini-4-carbon", None, &[]).unwrap();
        assert_eq!(a.id, "u0");

        let next = mgr
            .mark_quota_exhausted("u0", "gemini-4-carbon", "limit reached", Some("18:30".into()), 600)
            .expect("should relay to u1");
        assert_eq!(next.id, "u1");
        assert_eq!(mgr.active_target().id, "u1");
        assert_eq!(mgr.relay_count(), 1);

        let next2 = mgr
            .mark_quota_exhausted("u1", "gemini-4-carbon", "limit reached", None, 600)
            .expect("should relay to u2");
        assert_eq!(next2.id, "u2");

        let none_left = mgr.mark_quota_exhausted("u2", "gemini-4-carbon", "limit reached", None, 600);
        assert!(none_left.is_none());
        assert!(mgr.select_for_request("gemini-4-carbon", None, &[]).is_none());

        // Resetting restores u0..u2
        mgr.reset_quota(None);
        assert!(mgr.select_for_request("gemini-4-carbon", None, &[]).is_some());

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn quota_detection_parses_english_and_chinese_signals() {
        let hit_en = detect_quota_exhaustion(
            "You've reached your limit for Gemini Pro. Limit resets in 2 hours.",
        )
        .expect("should detect EN quota");
        assert_eq!(hit_en.1.as_deref(), Some("约 2 小时后重置"));
        assert_eq!(hit_en.2, 7200);

        let hit_zh = detect_quota_exhaustion("你已达到使用上限，将于 18:30 重置。")
            .expect("should detect ZH quota");
        assert_eq!(hit_zh.1.as_deref(), Some("预计 18:30 重置"));

        assert!(detect_quota_exhaustion("Here is your Rust code implementation.").is_none());
    }

    #[test]
    fn persists_and_restores_cooldown_and_exhausted_models_across_restart() {
        let dir = std::env::temp_dir().join(format!("gb_acc_persist_{}", Uuid::new_v4().simple()));
        let path = dir.join("accounts.json");

        {
            let mgr = AccountManager::load_or_init(Some(path.clone()), &[0, 1], None, true, 600);
            // Account-wide cooldown on u0
            let _ = mgr.mark_quota_exhausted(
                "u0",
                "gemini-web-auto",
                "account limit reached",
                Some("约 1 小时后重置".into()),
                3600,
            );
            // Per-model exhaustion on u1
            let _ = mgr.mark_quota_exhausted(
                "u1",
                "gemini-4-carbon",
                "pro model limit",
                Some("预计 19:00 重置".into()),
                1800,
            );
            // Persist strategy & patrol config too
            mgr.update_scheduling(
                SchedulingStrategy::ModelRouting,
                Some(false),
                Some(HashMap::from([("gemini-4-neon".into(), "u1".into())])),
            )
            .expect("update_scheduling");
            mgr.set_patrol_config(Some(true), Some(300), Some(true))
                .expect("set_patrol_config");
        }

        // Verify atomic write left zero sibling .tmp files behind
        let leftover_tmps: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty(), "atomic write must not leave tmp files");

        // Reload fresh manager (simulating gateway restart)
        let reloaded = AccountManager::load_or_init(Some(path.clone()), &[], None, true, 600);
        assert_eq!(reloaded.strategy(), SchedulingStrategy::ModelRouting);
        assert!(!reloaded.auto_relay_enabled());
        assert_eq!(
            reloaded.model_routes().get("gemini-4-neon").map(String::as_str),
            Some("u1")
        );
        let patrol = reloaded.patrol_config();
        assert!(patrol.enabled);
        assert_eq!(patrol.interval_secs, 300);

        let snaps = reloaded.list_snapshots();
        let u0 = snaps.iter().find(|s| s.id == "u0").unwrap();
        let u1 = snaps.iter().find(|s| s.id == "u1").unwrap();
        assert_eq!(u0.status, AccountStatus::Exhausted);
        assert!(u0.cooldown_remaining_secs > 3000);
        assert!(u0.cooldown_until_ts.is_some());
        assert_eq!(u1.status, AccountStatus::Cooldown);
        assert_eq!(u1.exhausted_models, vec!["gemini-4-carbon".to_string()]);
        assert_eq!(u1.exhausted_model_details.len(), 1);
        assert!(u1.exhausted_model_details[0].remaining_secs > 1500);

        // u1 must reject exhausted gemini-4-carbon, but still serve gemini-4-neon!
        assert!(reloaded
            .select_for_request("gemini-4-carbon", Some("u1"), &[])
            .is_none());
        let ok_neon = reloaded
            .select_for_request("gemini-4-neon", None, &[])
            .expect("u1 should still serve gemini-4-neon");
        assert_eq!(ok_neon.id, "u1");

        // Expired entries in persisted file must be pruned cleanly on reload
        let mut raw_val: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        raw_val["runtime_states"]["u0"]["cooldown_until_ts"] = serde_json::json!(1);
        raw_val["runtime_states"]["u1"]["exhausted_models"]["gemini-4-carbon"]["until_ts"] =
            serde_json::json!(1);
        fs::write(&path, serde_json::to_string_pretty(&raw_val).unwrap()).unwrap();

        let after_expiry = AccountManager::load_or_init(Some(path.clone()), &[], None, true, 600);
        let snaps2 = after_expiry.list_snapshots();
        assert!(snaps2.iter().all(|s| s.status == AccountStatus::Ready));
        assert!(snaps2.iter().all(|s| s.exhausted_models.is_empty()));
        assert!(snaps2.iter().all(|s| s.cooldown_remaining_secs == 0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_legacy_v1_accounts_json_cleanly() {
        let dir = std::env::temp_dir().join(format!("gb_acc_v1_{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("accounts.json");
        let v1_json = r#"{
            "version": 1,
            "active_account_id": "u1",
            "auto_relay": false,
            "accounts": [
                {"id": "u0", "label": "账号 A", "authuser": 0, "enabled": true, "priority": 0},
                {"id": "u1", "label": "账号 B", "authuser": 1, "enabled": true, "priority": 1}
            ]
        }"#;
        fs::write(&path, v1_json).unwrap();

        let mgr = AccountManager::load_or_init(Some(path.clone()), &[], None, true, 600);
        assert_eq!(mgr.active_target().id, "u1");
        assert!(!mgr.auto_relay_enabled());
        assert_eq!(mgr.strategy(), SchedulingStrategy::Relay);
        assert!(!mgr.patrol_config().enabled);
        assert_eq!(mgr.list_snapshots().len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_routing_and_load_balance_strategies_behave_accurately() {
        let dir = std::env::temp_dir().join(format!("gb_acc_strat_{}", Uuid::new_v4().simple()));
        let path = dir.join("accounts.json");
        let mgr = Arc::new(AccountManager::load_or_init(
            Some(path.clone()),
            &[0, 1, 2],
            None,
            true,
            600,
        ));

        // 1. Model routing: carbon -> u2, helium -> u1
        mgr.update_scheduling(
            SchedulingStrategy::ModelRouting,
            Some(true),
            Some(HashMap::from([
                ("gemini-4-carbon".into(), "u2".into()),
                ("gemini-4-helium".into(), "u1".into()),
            ])),
        )
        .expect("set model routing");

        assert_eq!(
            mgr.select_for_request("gemini-4-carbon", None, &[])
                .unwrap()
                .id,
            "u2"
        );
        assert_eq!(
            mgr.select_for_request("gemini-4-helium", None, &[])
                .unwrap()
                .id,
            "u1"
        );
        // When u2 hits carbon limit, auto_relay falls back to next available (u0)
        let _ = mgr.mark_quota_exhausted("u2", "gemini-4-carbon", "limited", None, 600);
        assert_eq!(
            mgr.select_for_request("gemini-4-carbon", None, &[])
                .unwrap()
                .id,
            "u0"
        );
        // Unknown target account in model_routes must error
        assert!(mgr
            .update_scheduling(
                SchedulingStrategy::ModelRouting,
                None,
                Some(HashMap::from([("gemini-4-neon".into(), "u99".into())])),
            )
            .is_err());

        // 2. Load balance: skips cooled u2 for carbon, balances across ready u0/u1, respects in_flight
        mgr.reset_quota(None);
        mgr.update_scheduling(SchedulingStrategy::LoadBalance, Some(true), None)
            .expect("set load balance");
        let first = mgr.select_for_request("gemini-4-neon", None, &[]).unwrap();
        let second = mgr.select_for_request("gemini-4-neon", None, &[]).unwrap();
        let third = mgr.select_for_request("gemini-4-neon", None, &[]).unwrap();
        assert_eq!(first.id, "u0");
        assert_eq!(second.id, "u1");
        assert_eq!(third.id, "u2");

        // Holding in_flight on u0 forces next pick to u1 even though u0 would be next by dispatch count
        let _guard0 = mgr.begin_in_flight("u0");
        let fourth = mgr.select_for_request("gemini-4-neon", None, &[]).unwrap();
        assert_eq!(fourth.id, "u1");
        drop(_guard0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quota_probe_transitions_emit_exhausted_and_recovered_alerts() {
        let dir = std::env::temp_dir().join(format!("gb_acc_probe_{}", Uuid::new_v4().simple()));
        let path = dir.join("accounts.json");
        let mgr = AccountManager::load_or_init(Some(path.clone()), &[0], None, true, 600);

        // Probe 1: gemini-4-carbon limited
        mgr.update_quota_report(
            "u0",
            AccountQuotaReport {
                account_id: "u0".into(),
                authuser: 0,
                email: Some("a@example.com".into()),
                plan_tier: Some("Pro".into()),
                active_model: Some("Gemini 4 Carbon".into()),
                logged_in: true,
                models: vec![
                    ModelQuotaEntry {
                        model_id: "gemini-4-carbon".into(),
                        label: "Carbon".into(),
                        status: "limited".into(),
                        note: Some("You've reached your limit. Resets in 2 hours.".into()),
                    },
                    ModelQuotaEntry {
                        model_id: "gemini-4-helium".into(),
                        label: "Helium".into(),
                        status: "available".into(),
                        note: None,
                    },
                ],
                banners: vec![],
                reset_hint: None,
                checked_at: now_unix_ts(),
            },
        );

        let snap1 = mgr.list_snapshots().into_iter().next().unwrap();
        assert_eq!(snap1.status, AccountStatus::Cooldown);
        assert_eq!(snap1.exhausted_models, vec!["gemini-4-carbon".to_string()]);
        assert_eq!(mgr.alert_counts().1, 1);
        assert_eq!(mgr.list_alerts()[0].kind, QuotaAlertKind::ModelLimited);

        // Probe 2: gemini-4-carbon recovered -> should clear exhaustion & emit Recovered alert
        mgr.update_quota_report(
            "u0",
            AccountQuotaReport {
                account_id: "u0".into(),
                authuser: 0,
                email: Some("a@example.com".into()),
                plan_tier: Some("Pro".into()),
                active_model: Some("Gemini 4 Carbon".into()),
                logged_in: true,
                models: vec![ModelQuotaEntry {
                    model_id: "gemini-4-carbon".into(),
                    label: "Carbon".into(),
                    status: "available".into(),
                    note: None,
                }],
                banners: vec![],
                reset_hint: None,
                checked_at: now_unix_ts(),
            },
        );

        let snap2 = mgr.list_snapshots().into_iter().next().unwrap();
        assert_eq!(snap2.status, AccountStatus::Ready);
        assert!(snap2.exhausted_models.is_empty());
        assert_eq!(mgr.list_alerts()[0].kind, QuotaAlertKind::Recovered);
        assert_eq!(mgr.alert_counts().1, 2);

        // Acknowledge all alerts
        let acked = mgr.ack_alerts(None);
        assert_eq!(acked, 2);
        assert_eq!(mgr.alert_counts().1, 0);

        // Patrol interval validation
        assert!(mgr.set_patrol_config(Some(true), Some(10), None).is_err());
        assert!(mgr.set_patrol_config(Some(true), Some(120), Some(true)).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_saves_never_regress_persisted_state() {
        let dir = std::env::temp_dir().join(format!("gb_acc_conc_{}", Uuid::new_v4().simple()));
        let path = dir.join("accounts.json");
        let mgr = Arc::new(AccountManager::load_or_init(
            Some(path.clone()),
            &[0, 1, 2],
            None,
            true,
            600,
        ));

        let mut handles = Vec::new();
        for tid in 0..8usize {
            let m = Arc::clone(&mgr);
            handles.push(std::thread::spawn(move || {
                for step in 0..15usize {
                    match (tid + step) % 4 {
                        0 => {
                            let _ = m.update_scheduling(
                                SchedulingStrategy::ModelRouting,
                                Some(true),
                                Some(HashMap::from([
                                    ("gemini-web-auto".into(), "u0".into()),
                                    ("gemini-4-carbon".into(), format!("u{}", step % 3)),
                                ])),
                            );
                        }
                        1 => {
                            let _ = m.mark_quota_exhausted(
                                "u1",
                                "gemini-4-neon",
                                "rate limit",
                                None,
                                900,
                            );
                        }
                        2 => {
                            let _ = m.set_patrol_config(Some(step % 2 == 0), Some(300), Some(true));
                        }
                        _ => {
                            let _ = m.reset_quota(Some("u1"));
                        }
                    }
                }
            }));
        }
        for h in handles {
            h.join().expect("worker thread panicked");
        }

        // Final reloaded disk state must exactly match final in-memory state
        let expected_strategy = mgr.strategy();
        let expected_routes = mgr.model_routes();
        let expected_patrol = mgr.patrol_config();
        let expected_u1_ex = mgr
            .list_snapshots()
            .into_iter()
            .find(|a| a.id == "u1")
            .unwrap()
            .exhausted_models;

        let reloaded = AccountManager::load_or_init(Some(path.clone()), &[], None, true, 600);
        assert_eq!(reloaded.strategy(), expected_strategy);
        assert_eq!(reloaded.model_routes(), expected_routes);
        assert_eq!(reloaded.patrol_config(), expected_patrol);
        let reloaded_u1_ex = reloaded
            .list_snapshots()
            .into_iter()
            .find(|a| a.id == "u1")
            .unwrap()
            .exhausted_models;
        assert_eq!(reloaded_u1_ex, expected_u1_ex);

        let leftover_tmps: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn incomplete_or_unknown_probe_never_clears_active_cooldown() {
        let dir = std::env::temp_dir().join(format!("gb_acc_unk_{}", Uuid::new_v4().simple()));
        let path = dir.join("accounts.json");
        let mgr = AccountManager::load_or_init(Some(path.clone()), &[0], None, true, 600);

        // Set account-wide cooldown AND per-model exhaustion
        let _ = mgr.mark_quota_exhausted("u0", "gemini-web-auto", "account limit", None, 1800);
        let _ = mgr.mark_quota_exhausted("u0", "gemini-4-carbon", "pro limit", None, 1800);

        // Empty models report (e.g. menu didn't expand) must NOT clear unexpired cooldown or model limit
        mgr.update_quota_report(
            "u0",
            AccountQuotaReport {
                account_id: "u0".into(),
                authuser: 0,
                email: Some("a@example.com".into()),
                plan_tier: Some("Pro".into()),
                active_model: Some("Carbon".into()),
                logged_in: true,
                models: vec![],
                banners: vec![],
                reset_hint: None,
                checked_at: now_unix_ts(),
            },
        );
        let snap1 = mgr.list_snapshots().into_iter().next().unwrap();
        assert_eq!(snap1.status, AccountStatus::Exhausted);
        assert!(snap1.cooldown_remaining_secs > 1500);
        assert_eq!(snap1.exhausted_models, vec!["gemini-4-carbon".to_string()]);

        // Unknown-status model report (locked/unexpanded picker fallback) must also NOT clear cooldown
        mgr.update_quota_report(
            "u0",
            AccountQuotaReport {
                account_id: "u0".into(),
                authuser: 0,
                email: Some("a@example.com".into()),
                plan_tier: Some("Pro".into()),
                active_model: Some("Carbon".into()),
                logged_in: true,
                models: vec![ModelQuotaEntry {
                    model_id: "gemini-4-carbon".into(),
                    label: "Carbon".into(),
                    status: "unknown".into(),
                    note: Some("菜单未展开".into()),
                }],
                banners: vec![],
                reset_hint: None,
                checked_at: now_unix_ts(),
            },
        );
        let snap2 = mgr.list_snapshots().into_iter().next().unwrap();
        assert_eq!(snap2.status, AccountStatus::Exhausted);
        assert!(snap2.cooldown_remaining_secs > 1500);
        assert_eq!(snap2.exhausted_models, vec!["gemini-4-carbon".to_string()]);

        // Positive `available` confirmation from expanded picker DOES recover both
        mgr.update_quota_report(
            "u0",
            AccountQuotaReport {
                account_id: "u0".into(),
                authuser: 0,
                email: Some("a@example.com".into()),
                plan_tier: Some("Pro".into()),
                active_model: Some("Carbon".into()),
                logged_in: true,
                models: vec![ModelQuotaEntry {
                    model_id: "gemini-4-carbon".into(),
                    label: "Carbon".into(),
                    status: "available".into(),
                    note: None,
                }],
                banners: vec![],
                reset_hint: None,
                checked_at: now_unix_ts(),
            },
        );
        let snap3 = mgr.list_snapshots().into_iter().next().unwrap();
        assert_eq!(snap3.status, AccountStatus::Ready);
        assert_eq!(snap3.cooldown_remaining_secs, 0);
        assert!(snap3.exhausted_models.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_specific_limit_banner_preserves_other_healthy_models() {
        let dir = std::env::temp_dir().join(format!("gb_acc_banner_{}", Uuid::new_v4().simple()));
        let path = dir.join("accounts.json");
        let mgr = AccountManager::load_or_init(Some(path.clone()), &[0], None, true, 600);

        // Banner specifically mentions Gemini Pro while Helium is available
        mgr.update_quota_report(
            "u0",
            AccountQuotaReport {
                account_id: "u0".into(),
                authuser: 0,
                email: Some("a@example.com".into()),
                plan_tier: Some("Pro".into()),
                active_model: Some("Gemini Pro".into()),
                logged_in: true,
                models: vec![
                    ModelQuotaEntry {
                        model_id: "gemini-4-neon".into(),
                        label: "Pro".into(),
                        status: "limited".into(),
                        note: Some("Limit resets in 2 hours".into()),
                    },
                    ModelQuotaEntry {
                        model_id: "gemini-4-helium".into(),
                        label: "Helium Fast".into(),
                        status: "available".into(),
                        note: None,
                    },
                ],
                banners: vec![
                    "You've reached your limit for Gemini Pro. Limit resets in 2 hours.".into(),
                ],
                reset_hint: Some("约 2 小时后重置".into()),
                checked_at: now_unix_ts(),
            },
        );

        let snap = mgr.list_snapshots().into_iter().next().unwrap();
        // Must be per-model Cooldown, NOT account-wide Exhausted!
        assert_eq!(snap.status, AccountStatus::Cooldown);
        assert_eq!(snap.cooldown_remaining_secs, 0);
        assert!(snap.cooldown_until_ts.is_none());
        assert_eq!(snap.exhausted_models, vec!["gemini-4-neon".to_string()]);
        // gemini-4-neon is blocked on u0, while healthy gemini-4-helium stays selectable!
        assert!(mgr.select_for_request("gemini-4-neon", None, &[]).is_none());
        let ok_helium = mgr
            .select_for_request("gemini-4-helium", None, &[])
            .expect("healthy helium must remain selectable");
        assert_eq!(ok_helium.id, "u0");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_report_banner_limit_beats_clickable_menu_and_preserves_reset_hint() {
        let dir = std::env::temp_dir().join(format!("gb_acc_conflict_{}", Uuid::new_v4().simple()));
        let path = dir.join("accounts.json");
        let mgr = AccountManager::load_or_init(Some(path.clone()), &[0], None, true, 600);

        // Case A: Banner says Gemini Pro hit 2-hour limit, while picker menu STILL marks Pro clickable/available.
        mgr.update_quota_report(
            "u0",
            AccountQuotaReport {
                account_id: "u0".into(),
                authuser: 0,
                email: Some("a@example.com".into()),
                plan_tier: Some("Pro".into()),
                active_model: Some("Gemini Pro".into()),
                logged_in: true,
                models: vec![
                    ModelQuotaEntry {
                        model_id: "gemini-4-neon".into(),
                        label: "Pro".into(),
                        status: "available".into(),
                        note: None,
                    },
                    ModelQuotaEntry {
                        model_id: "gemini-4-helium".into(),
                        label: "Helium Fast".into(),
                        status: "available".into(),
                        note: None,
                    },
                ],
                banners: vec![
                    "You've reached your limit for Gemini Pro. Limit resets in 2 hours.".into(),
                ],
                reset_hint: Some("约 2 小时后重置".into()),
                checked_at: now_unix_ts(),
            },
        );

        let snap_a = mgr.list_snapshots().into_iter().next().unwrap();
        assert_eq!(snap_a.status, AccountStatus::Cooldown);
        assert_eq!(snap_a.exhausted_models, vec!["gemini-4-neon".to_string()]);
        assert_eq!(snap_a.exhausted_model_details.len(), 1);
        assert!(snap_a.exhausted_model_details[0].remaining_secs > 7000);
        assert_eq!(
            snap_a.exhausted_model_details[0].reset_hint.as_deref(),
            Some("约 2 小时后重置")
        );
        // Must NOT emit a bogus Recovered alert in the same tick!
        assert!(
            mgr.list_alerts()
                .iter()
                .all(|a| a.kind != QuotaAlertKind::Recovered),
            "conflicting clickable menu item must not emit Recovered alert"
        );
        assert!(mgr.select_for_request("gemini-4-neon", None, &[]).is_none());
        assert!(mgr.select_for_request("gemini-4-helium", None, &[]).is_some());

        // Case B: Banner gives explicit 3 hours (10800s), while menu item says limited WITHOUT any time hint.
        // Must preserve 10800s and banner hint instead of downgrading to default_cd (600s).
        mgr.update_quota_report(
            "u0",
            AccountQuotaReport {
                account_id: "u0".into(),
                authuser: 0,
                email: Some("a@example.com".into()),
                plan_tier: Some("Pro".into()),
                active_model: Some("Gemini Pro".into()),
                logged_in: true,
                models: vec![ModelQuotaEntry {
                    model_id: "gemini-4-neon".into(),
                    label: "Pro".into(),
                    status: "limited".into(),
                    note: Some("已达上限".into()),
                }],
                banners: vec![
                    "You've reached your limit for Gemini Pro. Limit resets in 3 hours.".into(),
                ],
                reset_hint: Some("约 3 小时后重置".into()),
                checked_at: now_unix_ts(),
            },
        );

        let snap_b = mgr.list_snapshots().into_iter().next().unwrap();
        assert_eq!(snap_b.exhausted_model_details.len(), 1);
        assert!(
            snap_b.exhausted_model_details[0].remaining_secs > 10_000,
            "menu entry without time hint must not downgrade banner's 3-hour cooldown"
        );
        assert_eq!(
            snap_b.exhausted_model_details[0].reset_hint.as_deref(),
            Some("约 3 小时后重置")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_report_duplicate_model_entries_preserve_limit_regardless_of_order() {
        let dir = std::env::temp_dir().join(format!("gb_acc_dup_model_{}", Uuid::new_v4().simple()));
        let path = dir.join("accounts.json");
        let mgr = AccountManager::load_or_init(Some(path.clone()), &[0, 1], None, true, 600);

        // Order 1: [limited, available] on u0 (fresh account)
        mgr.update_quota_report(
            "u0",
            AccountQuotaReport {
                account_id: "u0".into(),
                authuser: 0,
                email: Some("a@example.com".into()),
                plan_tier: Some("Pro".into()),
                active_model: Some("Gemini 4 Carbon".into()),
                logged_in: true,
                models: vec![
                    ModelQuotaEntry {
                        model_id: "gemini-4-carbon".into(),
                        label: "Pro".into(),
                        status: "limited".into(),
                        note: Some("You've reached your limit. Limit resets in 2 hours.".into()),
                    },
                    ModelQuotaEntry {
                        model_id: "gemini-4-carbon".into(),
                        label: "Gemini 4 Carbon".into(),
                        status: "available".into(),
                        note: None,
                    },
                ],
                banners: vec![],
                reset_hint: None,
                checked_at: now_unix_ts(),
            },
        );

        // Order 2: [available, limited] on u1
        mgr.update_quota_report(
            "u1",
            AccountQuotaReport {
                account_id: "u1".into(),
                authuser: 1,
                email: Some("b@example.com".into()),
                plan_tier: Some("Pro".into()),
                active_model: Some("Gemini 4 Carbon".into()),
                logged_in: true,
                models: vec![
                    ModelQuotaEntry {
                        model_id: "gemini-4-carbon".into(),
                        label: "Gemini 4 Carbon".into(),
                        status: "available".into(),
                        note: None,
                    },
                    ModelQuotaEntry {
                        model_id: "gemini-4-carbon".into(),
                        label: "Pro".into(),
                        status: "limited".into(),
                        note: Some("You've reached your limit. Limit resets in 2 hours.".into()),
                    },
                ],
                banners: vec![],
                reset_hint: None,
                checked_at: now_unix_ts(),
            },
        );

        let snaps = mgr.list_snapshots();
        for id in ["u0", "u1"] {
            let s = snaps.iter().find(|a| a.id == id).unwrap();
            assert_eq!(s.status, AccountStatus::Cooldown, "{id} should stay in cooldown");
            assert_eq!(s.exhausted_models, vec!["gemini-4-carbon".to_string()]);
        }
        assert!(
            mgr.list_alerts().iter().all(|a| a.kind != QuotaAlertKind::Recovered),
            "same-report [limited, available] must never emit bogus Recovered alert"
        );

        // Pre-existing exhausted u0 probed again with [limited, available] must stay limited with 0 Recovered alerts
        mgr.update_quota_report(
            "u0",
            AccountQuotaReport {
                account_id: "u0".into(),
                authuser: 0,
                email: Some("a@example.com".into()),
                plan_tier: Some("Pro".into()),
                active_model: Some("Gemini 4 Carbon".into()),
                logged_in: true,
                models: vec![
                    ModelQuotaEntry {
                        model_id: "gemini-4-carbon".into(),
                        label: "Pro".into(),
                        status: "limited".into(),
                        note: None,
                    },
                    ModelQuotaEntry {
                        model_id: "gemini-4-carbon".into(),
                        label: "Gemini 4 Carbon".into(),
                        status: "available".into(),
                        note: None,
                    },
                ],
                banners: vec![],
                reset_hint: None,
                checked_at: now_unix_ts(),
            },
        );
        let u0_after = mgr.list_snapshots().into_iter().find(|a| a.id == "u0").unwrap();
        assert_eq!(u0_after.status, AccountStatus::Cooldown);
        assert_eq!(u0_after.exhausted_models, vec!["gemini-4-carbon".to_string()]);
        assert!(u0_after.exhausted_model_details[0].remaining_secs > 7000);
        assert!(
            mgr.list_alerts().iter().all(|a| a.kind != QuotaAlertKind::Recovered),
            "re-probing pre-existing limited u0 with [limited, available] must not emit Recovered alert"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
