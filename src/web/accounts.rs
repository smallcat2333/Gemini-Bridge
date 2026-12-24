use crate::error::BridgeError;
use crate::protocol::now_unix_ts;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{info, warn};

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
    pub reset_hint: Option<String>,
    pub last_error: Option<String>,
    pub requests: u64,
    pub errors: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub quota_report: Option<AccountQuotaReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedAccounts {
    #[serde(default = "default_schema_version")]
    version: u32,
    #[serde(default)]
    active_account_id: Option<String>,
    #[serde(default = "default_true")]
    auto_relay: bool,
    accounts: Vec<AccountConfig>,
}

fn default_schema_version() -> u32 {
    1
}

struct AccountRuntime {
    config: AccountConfig,
    status: AccountStatus,
    cooldown_until: Option<Instant>,
    cooldown_until_ts: Option<u64>,
    /// Per-model quota exhaustion map: `model_id -> (expires_at, reset_hint)`
    exhausted_models: HashMap<String, (Instant, Option<String>)>,
    reset_hint: Option<String>,
    last_error: Option<String>,
    requests: u64,
    errors: u64,
    input_tokens: u64,
    output_tokens: u64,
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
            quota_report: None,
        }
    }

    fn refresh_expiry(&mut self, now: Instant) {
        self.exhausted_models.retain(|_, (until, _)| *until > now);
        if !self.config.enabled {
            self.status = AccountStatus::Disabled;
            return;
        }
        if matches!(self.status, AccountStatus::Cooldown | AccountStatus::Exhausted) {
            let expired = self.cooldown_until.is_none_or(|until| until <= now);
            if expired && self.exhausted_models.is_empty() {
                self.status = AccountStatus::Ready;
                self.cooldown_until = None;
                self.cooldown_until_ts = None;
                self.reset_hint = None;
            }
        }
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
        if let Some((until, _)) = self.exhausted_models.get(model) {
            if *until > now {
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
        let mut exhausted_models: Vec<String> = self
            .exhausted_models
            .iter()
            .filter_map(|(m, (until, _))| (*until > now).then(|| m.clone()))
            .collect();
        exhausted_models.sort();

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
    relay_count: u64,
}

impl ManagerInner {
    fn sort_accounts(&mut self) {
        self.accounts
            .sort_by_key(|a| (a.config.priority, a.config.authuser, a.config.id.clone()));
    }

    fn ensure_valid_active(&mut self) {
        if self.accounts.is_empty() {
            self.accounts.push(AccountRuntime::from_config(default_account_for(0)));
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

    fn refresh_all(&mut self, now: Instant) {
        for acc in &mut self.accounts {
            acc.refresh_expiry(now);
        }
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
}

impl AccountManager {
    pub fn load_or_init(
        override_path: Option<PathBuf>,
        initial_authusers: &[u32],
        default_app_url: Option<&str>,
        auto_relay: bool,
        default_cooldown_secs: u64,
    ) -> Self {
        let path = override_path.unwrap_or_else(default_accounts_path);
        let mut persisted: Option<PersistedAccounts> = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<PersistedAccounts>(&raw).ok())
            .filter(|p| !p.accounts.is_empty());

        let mut accounts: Vec<AccountRuntime> = if let Some(ref p) = persisted {
            p.accounts
                .iter()
                .cloned()
                .map(AccountRuntime::from_config)
                .collect()
        } else {
            Vec::new()
        };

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

        let active_id = persisted
            .take()
            .and_then(|p| p.active_account_id)
            .unwrap_or_else(|| accounts[0].config.id.clone());

        let mut inner = ManagerInner {
            accounts,
            active_id,
            auto_relay,
            relay_count: 0,
        };
        inner.sort_accounts();
        inner.ensure_valid_active();

        let mgr = Self {
            path,
            default_cooldown_secs: default_cooldown_secs.max(60),
            inner: Mutex::new(inner),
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

    pub fn relay_count(&self) -> u64 {
        self.inner.lock().map(|g| g.relay_count).unwrap_or(0)
    }

    pub fn active_target(&self) -> AccountTarget {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.refresh_all(now);
        g.ensure_valid_active();
        g.accounts
            .iter()
            .find(|a| a.config.id == g.active_id)
            .unwrap_or(&g.accounts[0])
            .to_target()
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
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.refresh_all(now);
        g.ensure_valid_active();
        let active_id = g.active_id.clone();
        g.accounts
            .iter()
            .map(|a| a.to_snapshot(&active_id, now))
            .collect()
    }

    /// Select the best available account for a request:
    /// 1. Explicit `preferred_id` if available and not excluded.
    /// 2. Currently active account if available for `model` and not excluded.
    /// 3. Next ready account in priority order (A -> B -> C) if `auto_relay` is enabled.
    pub fn select_for_request(
        &self,
        model: &str,
        preferred_id: Option<&str>,
        exclude_ids: &[String],
    ) -> Option<AccountTarget> {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.refresh_all(now);
        g.ensure_valid_active();

        let is_excluded = |id: &str| exclude_ids.iter().any(|x| x == id);

        if let Some(pref) = preferred_id.filter(|s| !s.trim().is_empty()) {
            if !is_excluded(pref) {
                if let Some(acc) = g
                    .accounts
                    .iter()
                    .find(|a| a.config.id == pref && a.is_available_for_model(model, now))
                {
                    return Some(acc.to_target());
                }
            }
        }

        if let Some(acc) = g.accounts.iter().find(|a| {
            a.config.id == g.active_id
                && !is_excluded(&a.config.id)
                && a.is_available_for_model(model, now)
        }) {
            return Some(acc.to_target());
        }

        if !g.auto_relay {
            return None;
        }

        // Rotate starting after the active account so A -> B -> C relays smoothly.
        let active_idx = g
            .accounts
            .iter()
            .position(|a| a.config.id == g.active_id)
            .unwrap_or(0);
        let len = g.accounts.len();
        for offset in 1..=len {
            let idx = (active_idx + offset) % len;
            let acc = &g.accounts[idx];
            if !is_excluded(&acc.config.id) && acc.is_available_for_model(model, now) {
                let target = acc.to_target();
                if g.active_id != target.id {
                    info!(
                        "Auto-relaying active account: {} -> {} (for model={model})",
                        g.active_id, target.id
                    );
                    g.active_id = target.id.clone();
                    g.relay_count += 1;
                }
                return Some(target);
            }
        }

        None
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

    /// Mark an account as quota-exhausted (or cooling down) and promote the next ready account if auto-relay is enabled.
    /// Returns the newly promoted next account target (if any).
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
        let until_ts = now_unix_ts() + secs;

        let next_target = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(acc) = g.accounts.iter_mut().find(|a| a.config.id == account_id) {
                acc.status = AccountStatus::Exhausted;
                acc.cooldown_until = Some(until);
                acc.cooldown_until_ts = Some(until_ts);
                acc.reset_hint = reset_hint.clone();
                acc.last_error = Some(reason.to_string());
                if !model.is_empty() && model != "gemini-web-auto" {
                    acc.exhausted_models
                        .insert(model.to_string(), (until, reset_hint));
                }
            }

            if !g.auto_relay {
                return None;
            }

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
                    g.active_id = target.id.clone();
                    g.relay_count += 1;
                    promoted = Some(target);
                    break;
                }
            }
            promoted
        };

        self.save_best_effort();
        next_target
    }

    pub fn mark_login_required(&self, account_id: &str, reason: &str) -> Option<AccountTarget> {
        let now = Instant::now();
        let next_target = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(acc) = g.accounts.iter_mut().find(|a| a.config.id == account_id) {
                acc.status = AccountStatus::LoginRequired;
                acc.last_error = Some(reason.to_string());
            }
            if !g.auto_relay {
                return None;
            }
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
                    g.active_id = target.id.clone();
                    g.relay_count += 1;
                    promoted = Some(target);
                    break;
                }
            }
            promoted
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

    pub fn update_quota_report(&self, account_id: &str, report: AccountQuotaReport) {
        let mut changed = false;
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(acc) = g.accounts.iter_mut().find(|a| a.config.id == account_id) {
                if let Some(ref e) = report.email {
                    if !e.is_empty() && acc.config.email.as_deref() != Some(e.as_str()) {
                        acc.config.email = Some(e.clone());
                        changed = true;
                    }
                }
                if let Some(ref tier) = report.plan_tier {
                    if !tier.is_empty() && acc.config.plan_tier.as_deref() != Some(tier.as_str()) {
                        acc.config.plan_tier = Some(tier.clone());
                        changed = true;
                    }
                }
                if !report.logged_in {
                    acc.status = AccountStatus::LoginRequired;
                } else if acc.status == AccountStatus::LoginRequired {
                    acc.status = if acc.config.enabled {
                        AccountStatus::Ready
                    } else {
                        AccountStatus::Disabled
                    };
                }
                if let Some(ref hint) = report.reset_hint {
                    acc.reset_hint = Some(hint.clone());
                }
                acc.quota_report = Some(report);
            }
        }
        if changed {
            self.save_best_effort();
        }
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
            g.accounts.len() < before
        };
        if removed {
            self.save_best_effort();
        }
        Ok(removed)
    }

    pub fn reset_quota(&self, account_id: Option<&str>) -> usize {
        let mut reset_count = 0usize;
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for acc in &mut g.accounts {
                if account_id.is_some_and(|id| acc.config.id != id) {
                    continue;
                }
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
                reset_count += 1;
            }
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
        let payload = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            PersistedAccounts {
                version: 1,
                active_account_id: Some(g.active_id.clone()),
                auto_relay: g.auto_relay,
                accounts: g.accounts.iter().map(|a| a.config.clone()).collect(),
            }
        };
        let Ok(json_str) = serde_json::to_string_pretty(&payload) else {
            return;
        };
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = self.path.with_extension("json.tmp");
        if fs::write(&tmp, &json_str).is_ok() {
            if fs::rename(&tmp, &self.path).is_err() {
                let _ = fs::write(&self.path, &json_str);
                let _ = fs::remove_file(&tmp);
            }
        }
    }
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
}
