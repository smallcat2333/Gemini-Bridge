use crate::error::BridgeError;
use crate::protocol::now_unix_ts;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::Instant;
use tokio::sync::{oneshot, Mutex};
use uuid::Uuid;

/// Maximum automatic permission clicks allowed within a single prompt turn before circuit-breaking.
pub const MAX_AUTO_APPROVALS_PER_TURN: usize = 8;

/// Cooldown window (ms) during which an identical permission card fingerprint will not be re-clicked.
pub const FINGERPRINT_COOLDOWN_MS: u64 = 1500;

const MAX_PERMISSION_AUDIT_HISTORY: usize = 100;

/// Permission handling strategy for Gemini confirmation cards (e.g. `关联文件夹` / `跳过` / `允许`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Phase 1 default: automatically click `允许` (`Allow`) with idempotency & circuit-breaker guardrails.
    #[default]
    Bypass,
    /// Read-only safety mode: automatically click `跳过` (`Skip` / `Deny`).
    Deny,
    /// Fail immediately with `BridgeError::Blocked` (exit code 3 / HTTP 409) without clicking.
    #[value(alias = "fail_fast")]
    FailFast,
    /// Phase 2 projection mode: hold the turn stream open and wait for an external host decision
    /// via `POST /api/permissions/:id/decision`.
    Project,
}

impl PermissionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Bypass => "bypass",
            Self::Deny => "deny",
            Self::FailFast => "fail_fast",
            Self::Project => "project",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bypass" | "auto" | "allow" | "auto_allow" => Some(Self::Bypass),
            "deny" | "skip" | "auto_skip" | "readonly" => Some(Self::Deny),
            "fail_fast" | "fail-fast" | "failfast" | "block" | "strict" => Some(Self::FailFast),
            "project" | "projected" | "ask" | "interactive" => Some(Self::Project),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind {
    ConnectFolders,
    RunCommand,
    WorkspaceAction,
    Unknown,
}

impl PermissionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ConnectFolders => "connect_folders",
            Self::RunCommand => "run_command",
            Self::WorkspaceAction => "workspace_action",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    Allow,
    Skip,
}

impl PermissionDecision {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Skip => "skip",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "allow" | "approve" | "confirm" | "yes" | "允许" => Some(Self::Allow),
            "skip" | "deny" | "reject" | "cancel" | "no" | "跳过" => Some(Self::Skip),
            _ => None,
        }
    }
}

/// Structured representation of a detected Gemini permission confirmation card.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionPrompt {
    pub id: String,
    pub session_key: Option<String>,
    pub tab_target_id: String,
    pub kind: PermissionKind,
    pub title: String,
    pub summary: String,
    pub targets: Vec<String>,
    pub allow_label: String,
    pub deny_label: String,
    pub fingerprint: u64,
    pub ts: u64,
}

/// Audit record persisted per auto-handled or projected permission card.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionAuditEntry {
    pub id: String,
    pub ts: u64,
    pub session_key: Option<String>,
    pub mode: String,
    pub decision: String,
    pub kind: String,
    pub title: String,
    pub summary: String,
    pub targets: Vec<String>,
    pub click_method: String,
}

struct PendingProjectedPermission {
    prompt: PermissionPrompt,
    tx: oneshot::Sender<PermissionDecision>,
}

struct PendingPermissionGuard {
    pending: std::sync::Arc<Mutex<HashMap<String, PendingProjectedPermission>>>,
    id: String,
    armed: bool,
}

impl PendingPermissionGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingPermissionGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut guard) = self.pending.try_lock() {
            guard.remove(&self.id);
        } else {
            let pending = std::sync::Arc::clone(&self.pending);
            let id = self.id.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    pending.lock().await.remove(&id);
                });
            }
        }
    }
}

/// Central policy & projection broker shared between `WebPool` and HTTP management routes.
/// - Supports 0ms runtime hot-switching of `PermissionMode` from Harness UI.
/// - Executes instant synchronous decisions in `Bypass` / `Deny` / `FailFast` modes.
/// - Pre-wires async `oneshot` suspension queue for Phase 2 `Project` mode.
pub struct PermissionBroker {
    mode: RwLock<PermissionMode>,
    pending: std::sync::Arc<Mutex<HashMap<String, PendingProjectedPermission>>>,
    audit_log: Mutex<VecDeque<PermissionAuditEntry>>,
    pub auto_approved_total: AtomicU64,
    pub auto_skipped_total: AtomicU64,
}

impl PermissionBroker {
    pub fn new(initial_mode: PermissionMode) -> Self {
        Self {
            mode: RwLock::new(initial_mode),
            pending: std::sync::Arc::new(Mutex::new(HashMap::new())),
            audit_log: Mutex::new(VecDeque::with_capacity(MAX_PERMISSION_AUDIT_HISTORY)),
            auto_approved_total: AtomicU64::new(0),
            auto_skipped_total: AtomicU64::new(0),
        }
    }

    pub fn current_mode(&self) -> PermissionMode {
        self.mode.read().map(|g| *g).unwrap_or_default()
    }

    pub fn set_mode(&self, next: PermissionMode) {
        if let Ok(mut g) = self.mode.write() {
            *g = next;
        }
    }

    pub async fn pending_count(&self) -> usize {
        self.pending.lock().await.len()
    }

    pub async fn list_pending(&self) -> Vec<PermissionPrompt> {
        let map = self.pending.lock().await;
        let mut list: Vec<PermissionPrompt> = map.values().map(|p| p.prompt.clone()).collect();
        list.sort_by_key(|p| p.ts);
        list
    }

    pub async fn list_audit(&self) -> Vec<PermissionAuditEntry> {
        self.audit_log.lock().await.iter().cloned().collect()
    }

    pub async fn record_audit(&self, entry: PermissionAuditEntry) {
        if entry.decision == "allow" {
            self.auto_approved_total.fetch_add(1, Ordering::Relaxed);
        } else if entry.decision == "skip" {
            self.auto_skipped_total.fetch_add(1, Ordering::Relaxed);
        }
        let mut guard = self.audit_log.lock().await;
        if guard.len() >= MAX_PERMISSION_AUDIT_HISTORY {
            guard.pop_back();
        }
        guard.push_front(entry);
    }

    /// Submit an external decision for a suspended Phase 2 `Project` permission prompt.
    pub async fn submit_projected_decision(
        &self,
        prompt_id: &str,
        decision: PermissionDecision,
    ) -> bool {
        let removed = self.pending.lock().await.remove(prompt_id);
        if let Some(item) = removed {
            let _ = item.tx.send(decision);
            true
        } else {
            false
        }
    }

    /// Cancel and remove a suspended `Project` permission prompt (e.g. when the SSE client disconnects).
    pub async fn cancel_projected(&self, prompt_id: &str) -> bool {
        self.pending.lock().await.remove(prompt_id).is_some()
    }

    /// Resolve a detected permission card according to `effective_mode`.
    pub async fn resolve(
        &self,
        effective_mode: PermissionMode,
        prompt: PermissionPrompt,
        deadline: Instant,
    ) -> Result<PermissionDecision, BridgeError> {
        match effective_mode {
            PermissionMode::Bypass => Ok(PermissionDecision::Allow),
            PermissionMode::Deny => Ok(PermissionDecision::Skip),
            PermissionMode::FailFast => Err(BridgeError::Blocked {
                reason: prompt.kind.as_str().to_string(),
                detail: format_blocked_detail(&prompt),
            }),
            PermissionMode::Project => {
                let id = prompt.id.clone();
                let fallback_detail = format_blocked_detail(&prompt);
                let kind_str = prompt.kind.as_str().to_string();
                let (tx, rx) = oneshot::channel();
                {
                    let mut guard = self.pending.lock().await;
                    guard.insert(id.clone(), PendingProjectedPermission { prompt, tx });
                }
                let mut cleanup_guard = PendingPermissionGuard {
                    pending: std::sync::Arc::clone(&self.pending),
                    id: id.clone(),
                    armed: true,
                };
                let remaining = deadline.saturating_duration_since(Instant::now());
                match tokio::time::timeout(remaining, rx).await {
                    Ok(Ok(decision)) => {
                        cleanup_guard.disarm();
                        Ok(decision)
                    }
                    _ => {
                        self.pending.lock().await.remove(&id);
                        cleanup_guard.disarm();
                        Err(BridgeError::Blocked {
                            reason: kind_str,
                            detail: format!("权限投射等待审批超时: {fallback_detail}"),
                        })
                    }
                }
            }
        }
    }
}

fn format_blocked_detail(prompt: &PermissionPrompt) -> String {
    if !prompt.title.is_empty() && !prompt.summary.is_empty() {
        format!("{}: {}", prompt.title, prompt.summary)
    } else if !prompt.summary.is_empty() {
        prompt.summary.clone()
    } else if !prompt.title.is_empty() {
        prompt.title.clone()
    } else {
        "Gemini permission confirmation required".to_string()
    }
}

pub fn classify_permission_kind(title: &str, summary: &str) -> PermissionKind {
    let combined = format!("{title} {summary}").to_lowercase();
    if combined.contains("文件夹")
        || combined.contains("目录")
        || combined.contains("folder")
        || combined.contains("directory")
    {
        PermissionKind::ConnectFolders
    } else if combined.contains("命令")
        || combined.contains("终端")
        || combined.contains("网络")
        || combined.contains("command")
        || combined.contains("shell")
        || combined.contains("powershell")
        || combined.contains("network")
    {
        PermissionKind::RunCommand
    } else if combined.contains("邮件")
        || combined.contains("日历")
        || combined.contains("发送")
        || combined.contains("gmail")
        || combined.contains("calendar")
        || combined.contains("drive")
    {
        PermissionKind::WorkspaceAction
    } else {
        PermissionKind::Unknown
    }
}

/// Extract structured target paths or items from Gemini card descriptions such as:
/// `"允许访问以下文件夹： • E:\Environment\Python314 • E:\Environment\py314_dev"`
pub fn parse_targets_from_summary(summary: &str) -> Vec<String> {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    if trimmed.contains('•') {
        return trimmed
            .split('•')
            .skip(1)
            .map(|s| s.trim().trim_matches(['\r', '\n', ' ']).to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }

    // Fallback: extract Windows paths (e.g. `E:\...` or `C:/...`) if present without bullets.
    let mut out = Vec::new();
    for token in trimmed.split_whitespace() {
        let clean = token
            .trim_matches(['"', '\'', ',', ';', '，', '；', '(', ')'])
            .to_string();
        let bytes = clean.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
            && !out.contains(&clean)
        {
            out.push(clean);
        }
    }
    out
}

pub fn compute_card_fingerprint(turn_anchor: usize, title: &str, summary: &str) -> u64 {
    let mut h = DefaultHasher::new();
    turn_anchor.hash(&mut h);
    title.trim().hash(&mut h);
    summary.trim().hash(&mut h);
    h.finish()
}

pub fn build_permission_prompt(
    turn_anchor: usize,
    session_key: Option<String>,
    tab_target_id: &str,
    title: String,
    summary: String,
    allow_label: String,
    deny_label: String,
) -> PermissionPrompt {
    let kind = classify_permission_kind(&title, &summary);
    let targets = parse_targets_from_summary(&summary);
    let fingerprint = compute_card_fingerprint(turn_anchor, &title, &summary);
    PermissionPrompt {
        id: format!("perm_{}", Uuid::new_v4().simple()),
        session_key,
        tab_target_id: tab_target_id.to_string(),
        kind,
        title,
        summary,
        targets,
        allow_label,
        deny_label,
        fingerprint,
        ts: now_unix_ts(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_connected_folder_targets_and_kind() {
        let title = "关联文件夹";
        let summary =
            "允许访问以下文件夹： • E:\\Environment\\Python314 • E:\\Environment\\py314_dev";
        assert_eq!(
            classify_permission_kind(title, summary),
            PermissionKind::ConnectFolders
        );
        let targets = parse_targets_from_summary(summary);
        assert_eq!(
            targets,
            vec![
                "E:\\Environment\\Python314".to_string(),
                "E:\\Environment\\py314_dev".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn broker_resolves_bypass_deny_and_fail_fast() {
        let broker = PermissionBroker::new(PermissionMode::Bypass);
        let prompt = build_permission_prompt(
            1,
            Some("sess_1".into()),
            "tab_1",
            "关联文件夹".into(),
            "允许访问以下文件夹： • E:\\Environment\\Python314".into(),
            "允许".into(),
            "跳过".into(),
        );
        let deadline = Instant::now() + std::time::Duration::from_secs(5);

        let d1 = broker
            .resolve(PermissionMode::Bypass, prompt.clone(), deadline)
            .await
            .unwrap();
        assert_eq!(d1, PermissionDecision::Allow);

        let d2 = broker
            .resolve(PermissionMode::Deny, prompt.clone(), deadline)
            .await
            .unwrap();
        assert_eq!(d2, PermissionDecision::Skip);

        let err = broker
            .resolve(PermissionMode::FailFast, prompt, deadline)
            .await
            .unwrap_err();
        assert!(matches!(err, BridgeError::Blocked { .. }));
    }

    #[tokio::test]
    async fn dropping_projected_permission_wait_cleans_up_pending_entry() {
        use std::time::Duration;
        let broker = std::sync::Arc::new(PermissionBroker::new(PermissionMode::Project));
        let prompt = build_permission_prompt(
            0,
            Some("sess-cancel".into()),
            "tab-1",
            "命令执行".into(),
            "Run cargo test".into(),
            "允许".into(),
            "跳过".into(),
        );
        let prompt_id = prompt.id.clone();

        let broker_task = std::sync::Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            broker_task
                .resolve(
                    PermissionMode::Project,
                    prompt,
                    Instant::now() + Duration::from_secs(30),
                )
                .await
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(broker.pending_count().await, 1);

        waiter.abort();
        let _ = waiter.await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        assert_eq!(broker.pending_count().await, 0);
        assert!(
            !broker
                .submit_projected_decision(&prompt_id, PermissionDecision::Allow)
                .await,
            "cancelled pending permission must no longer accept decisions"
        );
    }
}
