use crate::error::BridgeError;
use crate::protocol::now_unix_ts;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, oneshot};
use tracing::warn;
use uuid::Uuid;

/// Maximum automatic permission clicks allowed within a single prompt turn before circuit-breaking.
pub const MAX_AUTO_APPROVALS_PER_TURN: usize = 8;

/// Cooldown window (ms) during which an identical permission card fingerprint will not be re-clicked.
pub const FINGERPRINT_COOLDOWN_MS: u64 = 1500;

/// Default wait timeout (seconds) for interactive `project` mode human approvals.
pub const DEFAULT_PROJECT_TIMEOUT_SECS: u64 = 60;
pub const MIN_PROJECT_TIMEOUT_SECS: u64 = 5;
pub const MAX_PROJECT_TIMEOUT_SECS: u64 = 600;

const MAX_PERMISSION_AUDIT_HISTORY: usize = 500;
const MANAGEMENT_EVENT_CHANNEL_CAP: usize = 256;
const MANAGEMENT_EVENT_HISTORY_CAP: usize = 128;

fn default_true() -> bool {
    true
}

fn default_rule_priority() -> i32 {
    100
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(windows)]
fn replace_file_atomically(src: &Path, dst: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let src_w: Vec<u16> = src
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let dst_w: Vec<u16> = dst
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `src_w` and `dst_w` are valid null-terminated UTF-16 buffers that outlive the call.
    unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
        .map_err(|e| format!("原子替换 {} 失败（原文件未受损）: {e}", dst.display()))
    }
}

#[cfg(not(windows))]
fn replace_file_atomically(src: &Path, dst: &Path) -> Result<(), String> {
    fs::rename(src, dst)
        .map_err(|e| format!("原子替换 {} 失败（原文件未受损）: {e}", dst.display()))
}

/// Write bytes to a unique sibling temp file, fsync, and atomically replace `path`.
/// Never truncates `path` in place; removes temp file on any error.
pub fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if path.is_dir() {
        return Err(format!("目标路径 {} 是目录，无法覆盖写入", path.display()));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;

    let stem = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("permissions.json");
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut tmp_path = None;
    let mut tmp_file = None;
    for attempt in 0u32..32 {
        let candidate = parent.join(format!(".{stem}.gb-tmp-{pid}-{nanos}-{attempt}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                tmp_path = Some(candidate);
                tmp_file = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!("创建临时文件 {} 失败: {e}", candidate.display()));
            }
        }
    }

    let tmp_path = tmp_path.ok_or_else(|| "无法生成唯一临时文件名".to_string())?;
    let mut tmp_file = tmp_file.expect("tmp_file set with tmp_path");

    let write_res = tmp_file
        .write_all(bytes)
        .and_then(|_| tmp_file.sync_all())
        .map_err(|e| format!("写入临时文件 {} 失败: {e}", tmp_path.display()));
    drop(tmp_file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = replace_file_atomically(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Validate external storage path (e.g. from env override) against traversal or device paths.
pub fn validate_storage_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("持久化文件路径不能为空".to_string());
    }
    if trimmed.chars().any(|c| c == '\0' || (c as u32) < 0x20 || c == '\u{7f}') {
        return Err("持久化路径包含非法控制字符".to_string());
    }
    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return Err("持久化路径禁止使用 UNC 或设备路径前缀".to_string());
    }
    if trimmed
        .split(['/', '\\'])
        .any(|seg| seg == "..")
        || Path::new(trimmed)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("持久化路径禁止包含 '..' 路径穿越段".to_string());
    }
    Ok(PathBuf::from(trimmed))
}

pub fn default_permission_rules_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("GEMINI_BRIDGE_PERMISSION_RULES_PATH") {
        if let Ok(valid) = validate_storage_path(&explicit) {
            return valid;
        }
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local_app_data)
            .join("gemini-bridge")
            .join("permission-rules.json");
    }
    std::env::temp_dir().join("gemini-bridge-permission-rules.json")
}

pub fn default_permission_audit_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("GEMINI_BRIDGE_PERMISSION_AUDIT_PATH") {
        if let Ok(valid) = validate_storage_path(&explicit) {
            return valid;
        }
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local_app_data)
            .join("gemini-bridge")
            .join("permission-audit.json");
    }
    std::env::temp_dir().join("gemini-bridge-permission-audit.json")
}

/// Validate and normalize an external directory/file prefix for permission rules.
/// Rejects empty strings, control chars, `..` traversal, UNC/device prefixes (`\\`, `//`, `\\?\`, `\\.\`),
/// drive-relative paths (`C:foo`), and relative paths.
pub fn validate_and_normalize_rule_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_matches(['"', '\'']);
    if trimmed.is_empty() {
        return Err("目录路径不能为空".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c == '\0' || (c as u32) < 0x20 || c == '\u{7f}')
    {
        return Err("目录路径包含非法控制字符或空字节".to_string());
    }
    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return Err("目录路径禁止使用 UNC 网络路径或 Windows 设备路径（如 \\\\?\\、\\\\.\\）".to_string());
    }
    if trimmed.split(['/', '\\']).any(|seg| seg == "..")
        || Path::new(trimmed)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("目录路径禁止包含 '..' 路径穿越段".to_string());
    }

    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        if bytes.len() < 3 || (bytes[2] != b'\\' && bytes[2] != b'/') {
            return Err("Windows 目录路径必须为绝对路径（如 E:\\Project），禁止盘符相对路径".to_string());
        }
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let rest = &trimmed[2..];
        let mut segs: Vec<&str> = Vec::new();
        for seg in rest.split(['\\', '/']) {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg.contains(':') {
                return Err("目录路径包含非法冒号或备用数据流语法".to_string());
            }
            segs.push(seg);
        }
        if segs.is_empty() {
            return Ok(format!("{drive}:\\"));
        }
        return Ok(format!("{drive}:\\{}", segs.join("\\")));
    }

    if trimmed.starts_with('/') {
        let mut segs: Vec<&str> = Vec::new();
        for seg in trimmed.split(['/', '\\']) {
            if seg.is_empty() || seg == "." {
                continue;
            }
            segs.push(seg);
        }
        if segs.is_empty() {
            return Ok("/".to_string());
        }
        return Ok(format!("/{}", segs.join("/")));
    }

    Err("目录路径必须为绝对路径（例如 E:\\Project\\my-app 或 /workspace）".to_string())
}

/// Directory-boundary prefix check: `E:\Proj` matches `E:\Proj` and `E:\Proj\sub`,
/// but does NOT match `E:\Project2`. Case-insensitive for Windows drive paths.
pub fn path_matches_prefix(target_raw: &str, normalized_prefix: &str) -> bool {
    let Ok(target_norm) = validate_and_normalize_rule_path(target_raw) else {
        return false;
    };
    let Ok(prefix_norm) = validate_and_normalize_rule_path(normalized_prefix) else {
        return false;
    };

    let is_win_prefix = prefix_norm.len() >= 3
        && prefix_norm.as_bytes()[0].is_ascii_alphabetic()
        && prefix_norm.as_bytes()[1] == b':';
    let is_win_target = target_norm.len() >= 3
        && target_norm.as_bytes()[0].is_ascii_alphabetic()
        && target_norm.as_bytes()[1] == b':';

    if is_win_prefix != is_win_target {
        return false;
    }

    if is_win_prefix {
        let t_low = target_norm.to_ascii_lowercase();
        let p_low = prefix_norm.to_ascii_lowercase();
        if p_low.ends_with('\\') {
            t_low.starts_with(&p_low)
        } else {
            t_low == p_low
                || (t_low.starts_with(&p_low)
                    && t_low.as_bytes().get(p_low.len()) == Some(&b'\\'))
        }
    } else if prefix_norm == "/" {
        target_norm.starts_with('/')
    } else {
        target_norm == prefix_norm
            || (target_norm.starts_with(&prefix_norm)
                && target_norm.as_bytes().get(prefix_norm.len()) == Some(&b'/'))
    }
}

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
    /// Phase 2 projection mode: evaluate local rules first, then suspend for external approval
    /// via `POST /api/permissions/:id/decision` with timeout auto-handling.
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

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "connect_folders" | "folders" | "folder" | "dir" | "directory" => {
                Some(Self::ConnectFolders)
            }
            "run_command" | "command" | "cmd" | "shell" => Some(Self::RunCommand),
            "workspace_action" | "workspace" => Some(Self::WorkspaceAction),
            "unknown" | "other" => Some(Self::Unknown),
            _ => None,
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
            "skip" | "deny" | "reject" | "cancel" | "no" | "跳过" | "拒绝" => Some(Self::Skip),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionRuleAction {
    Allow,
    Skip,
    Ask,
}

impl PermissionRuleAction {
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "allow" | "approve" | "允许" => Some(Self::Allow),
            "skip" | "deny" | "reject" | "跳过" | "拒绝" => Some(Self::Skip),
            "ask" | "manual" | "prompt" | "询问" => Some(Self::Ask),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TimeoutAction {
    #[default]
    Skip,
    Block,
}

impl TimeoutAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Block => "block",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "skip" | "deny" | "auto_skip" | "跳过" => Some(Self::Skip),
            "block" | "fail" | "fail_fast" | "abort" | "阻塞" => Some(Self::Block),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionRule {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_rule_priority")]
    pub priority: i32,
    #[serde(default)]
    pub kind: Option<PermissionKind>,
    #[serde(default)]
    pub path_prefix: Option<String>,
    #[serde(default)]
    pub command_pattern: Option<String>,
    pub action: PermissionRuleAction,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PermissionRuleInput {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub priority: Option<i32>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub path_prefix: Option<String>,
    #[serde(default)]
    pub command_pattern: Option<String>,
    pub action: String,
    #[serde(default)]
    pub reason: Option<String>,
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
    #[serde(default)]
    pub timeout_secs: u64,
    #[serde(default)]
    pub expires_at: u64,
    #[serde(default)]
    pub expires_at_ms: u64,
    #[serde(default)]
    pub simulated: bool,
}

/// Audit record persisted per auto-handled, rule-matched, timed-out, or manually decided permission card.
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
    #[serde(default)]
    pub decision_source: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub matched_rule_id: Option<String>,
    #[serde(default)]
    pub matched_rule_name: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct PermissionAuditFilter {
    pub decision: Option<String>,
    pub kind: Option<String>,
    pub source: Option<String>,
    pub mode: Option<String>,
    pub query: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct PermissionResolution {
    pub decision: PermissionDecision,
    pub decision_source: String,
    pub reason: String,
    pub matched_rule_id: Option<String>,
    pub matched_rule_name: Option<String>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagementEvent {
    pub seq: u64,
    pub event: String,
    pub ts: u64,
    pub data: Value,
}

struct SubmittedDecision {
    decision: PermissionDecision,
    reason: Option<String>,
}

struct PendingProjectedPermission {
    prompt: PermissionPrompt,
    tx: oneshot::Sender<SubmittedDecision>,
}

struct PendingPermissionGuard {
    pending: Arc<StdMutex<HashMap<String, PendingProjectedPermission>>>,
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
        if let Ok(mut guard) = self.pending.lock() {
            guard.remove(&self.id);
        }
    }
}

fn sort_rules(rules: &mut [PermissionRule]) {
    rules.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn validate_rule_input(
    input: PermissionRuleInput,
    existing: Option<&PermissionRule>,
) -> Result<PermissionRule, String> {
    let action = PermissionRuleAction::parse_str(&input.action).ok_or_else(|| {
        format!(
            "不支持的规则动作 '{}'（应为 allow | skip | ask）",
            input.action
        )
    })?;

    let kind = match input.kind.as_deref().map(str::trim) {
        None | Some("") | Some("*") | Some("any") | Some("all") => None,
        Some(raw) => Some(PermissionKind::parse_str(raw).ok_or_else(|| {
            format!(
                "不支持的操作类型 '{}'（应为 connect_folders | run_command | workspace_action | unknown | any）",
                raw
            )
        })?),
    };

    let path_prefix = match input.path_prefix.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(raw) => Some(validate_and_normalize_rule_path(raw)?),
    };

    let command_pattern = match input.command_pattern.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(raw) => {
            if raw.chars().any(|c| c == '\0' || (c as u32) < 0x20 || c == '\u{7f}') {
                return Err("命令/摘要匹配关键词包含非法控制字符".to_string());
            }
            if raw.chars().count() > 256 {
                return Err("命令/摘要匹配关键词长度不能超过 256 字符".to_string());
            }
            Some(raw.to_string())
        }
    };

    let now = now_unix_ts();
    let id = existing
        .map(|e| e.id.clone())
        .or_else(|| {
            input
                .id
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| format!("rule_{}", Uuid::new_v4().simple()));

    if id.chars().any(|c| c == '\0' || (c as u32) < 0x20 || c == '/' || c == '\\') {
        return Err("规则 ID 包含非法字符".to_string());
    }

    let priority = input
        .priority
        .unwrap_or_else(|| existing.map(|e| e.priority).unwrap_or_else(default_rule_priority))
        .clamp(-10_000, 10_000);
    let enabled = input
        .enabled
        .unwrap_or_else(|| existing.map(|e| e.enabled).unwrap_or(true));
    let reason = input
        .reason
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| existing.map(|e| e.reason.clone()).unwrap_or_default());

    let raw_name = input
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| existing.map(|e| e.name.clone()).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| {
            let act = match action {
                PermissionRuleAction::Allow => "允许",
                PermissionRuleAction::Skip => "跳过",
                PermissionRuleAction::Ask => "询问",
            };
            if let Some(ref p) = path_prefix {
                format!("{act}目录 {p}")
            } else if let Some(ref c) = command_pattern {
                format!("{act}关键词 {c}")
            } else if let Some(k) = kind {
                format!("{act} {}", k.as_str())
            } else {
                format!("默认{act}规则")
            }
        });

    Ok(PermissionRule {
        id,
        name: raw_name,
        enabled,
        priority,
        kind,
        path_prefix,
        command_pattern,
        action,
        reason,
        created_at: existing.map(|e| e.created_at).unwrap_or(now),
        updated_at: now,
    })
}

pub fn rule_matches_prompt(rule: &PermissionRule, prompt: &PermissionPrompt) -> bool {
    if !rule.enabled {
        return false;
    }
    if let Some(rule_kind) = rule.kind {
        if rule_kind != prompt.kind {
            return false;
        }
    }
    if let Some(ref pat) = rule.command_pattern {
        let pat_low = pat.trim().to_ascii_lowercase();
        if !pat_low.is_empty() {
            let hay = format!("{} {}", prompt.title, prompt.summary).to_ascii_lowercase();
            if !hay.contains(&pat_low) {
                return false;
            }
        }
    }
    if let Some(ref prefix) = rule.path_prefix {
        let targets: Vec<String> = if !prompt.targets.is_empty() {
            prompt.targets.clone()
        } else {
            parse_targets_from_summary(&prompt.summary)
        };
        if targets.is_empty() {
            return false;
        }
        match rule.action {
            PermissionRuleAction::Allow => {
                if !targets.iter().all(|t| path_matches_prefix(t, prefix)) {
                    return false;
                }
            }
            PermissionRuleAction::Skip | PermissionRuleAction::Ask => {
                if !targets.iter().any(|t| path_matches_prefix(t, prefix)) {
                    return false;
                }
            }
        }
    }
    true
}

/// Central policy, rule, audit & SSE projection broker shared between `WebPool` and HTTP routes.
/// Strict concurrency invariant: NO lock is ever held across `.await` or disk I/O.
pub struct PermissionBroker {
    mode: RwLock<PermissionMode>,
    project_timeout_secs: AtomicU64,
    timeout_action: RwLock<TimeoutAction>,
    pending: Arc<StdMutex<HashMap<String, PendingProjectedPermission>>>,
    rules: StdMutex<Vec<PermissionRule>>,
    rules_path: Option<PathBuf>,
    rules_rev: AtomicU64,
    rules_disk_guard: Arc<StdMutex<u64>>,
    audit_log: StdMutex<VecDeque<PermissionAuditEntry>>,
    audit_path: Option<PathBuf>,
    audit_rev: AtomicU64,
    audit_disk_guard: Arc<StdMutex<u64>>,
    events_tx: broadcast::Sender<ManagementEvent>,
    event_seq: AtomicU64,
    event_history: StdMutex<VecDeque<ManagementEvent>>,
    pub auto_approved_total: AtomicU64,
    pub auto_skipped_total: AtomicU64,
}

impl PermissionBroker {
    pub fn new(initial_mode: PermissionMode) -> Self {
        Self::load_or_init(
            initial_mode,
            Some(default_permission_rules_path()),
            Some(default_permission_audit_path()),
        )
    }

    #[cfg(test)]
    pub fn new_in_memory(initial_mode: PermissionMode) -> Self {
        Self::load_or_init(initial_mode, None, None)
    }

    pub fn load_or_init(
        initial_mode: PermissionMode,
        rules_path: Option<PathBuf>,
        audit_path: Option<PathBuf>,
    ) -> Self {
        let initial_timeout = std::env::var("GEMINI_BRIDGE_PERMISSION_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|v| v.clamp(MIN_PROJECT_TIMEOUT_SECS, MAX_PROJECT_TIMEOUT_SECS))
            .unwrap_or(DEFAULT_PROJECT_TIMEOUT_SECS);

        let mut loaded_rules: Vec<PermissionRule> = rules_path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<Vec<PermissionRule>>(&raw).ok())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|mut r| {
                if let Some(ref p) = r.path_prefix {
                    match validate_and_normalize_rule_path(p) {
                        Ok(norm) => r.path_prefix = Some(norm),
                        Err(err) => {
                            warn!("忽略磁盘中非法路径规则 {}: {}", r.id, err);
                            return None;
                        }
                    }
                }
                Some(r)
            })
            .collect();
        sort_rules(&mut loaded_rules);

        let mut loaded_audit: VecDeque<PermissionAuditEntry> = audit_path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<Vec<PermissionAuditEntry>>(&raw).ok())
            .map(|mut v| {
                v.truncate(MAX_PERMISSION_AUDIT_HISTORY);
                VecDeque::from(v)
            })
            .unwrap_or_else(|| VecDeque::with_capacity(MAX_PERMISSION_AUDIT_HISTORY));

        let mut approved_init = 0u64;
        let mut skipped_init = 0u64;
        for item in loaded_audit.iter() {
            if item.decision == "allow" {
                approved_init += 1;
            } else if item.decision == "skip" {
                skipped_init += 1;
            }
        }
        while loaded_audit.len() > MAX_PERMISSION_AUDIT_HISTORY {
            loaded_audit.pop_back();
        }

        let (events_tx, _) = broadcast::channel(MANAGEMENT_EVENT_CHANNEL_CAP);
        Self {
            mode: RwLock::new(initial_mode),
            project_timeout_secs: AtomicU64::new(initial_timeout),
            timeout_action: RwLock::new(TimeoutAction::Skip),
            pending: Arc::new(StdMutex::new(HashMap::new())),
            rules: StdMutex::new(loaded_rules),
            rules_path,
            rules_rev: AtomicU64::new(0),
            rules_disk_guard: Arc::new(StdMutex::new(0)),
            audit_log: StdMutex::new(loaded_audit),
            audit_path,
            audit_rev: AtomicU64::new(0),
            audit_disk_guard: Arc::new(StdMutex::new(0)),
            events_tx,
            event_seq: AtomicU64::new(0),
            event_history: StdMutex::new(VecDeque::with_capacity(MANAGEMENT_EVENT_HISTORY_CAP)),
            auto_approved_total: AtomicU64::new(approved_init),
            auto_skipped_total: AtomicU64::new(skipped_init),
        }
    }

    pub fn current_mode(&self) -> PermissionMode {
        self.mode.read().map(|g| *g).unwrap_or_default()
    }

    pub fn set_mode(&self, next: PermissionMode) {
        if let Ok(mut g) = self.mode.write() {
            *g = next;
        }
        self.emit_event(
            "permission_mode_changed",
            json!({
                "permission_mode": next.as_str(),
                "project_timeout_secs": self.project_timeout_secs(),
                "timeout_action": self.timeout_action().as_str(),
            }),
        );
    }

    pub fn project_timeout_secs(&self) -> u64 {
        self.project_timeout_secs.load(Ordering::Relaxed)
    }

    pub fn timeout_action(&self) -> TimeoutAction {
        self.timeout_action.read().map(|g| *g).unwrap_or_default()
    }

    pub fn set_project_config(
        &self,
        timeout_secs: Option<u64>,
        timeout_action: Option<TimeoutAction>,
    ) -> Result<(u64, TimeoutAction), String> {
        if let Some(secs) = timeout_secs {
            if !(MIN_PROJECT_TIMEOUT_SECS..=MAX_PROJECT_TIMEOUT_SECS).contains(&secs) {
                return Err(format!(
                    "审批超时时间必须在 {MIN_PROJECT_TIMEOUT_SECS} 到 {MAX_PROJECT_TIMEOUT_SECS} 秒之间"
                ));
            }
            self.project_timeout_secs.store(secs, Ordering::Relaxed);
        }
        if let Some(act) = timeout_action {
            if let Ok(mut g) = self.timeout_action.write() {
                *g = act;
            }
        }
        let secs = self.project_timeout_secs();
        let act = self.timeout_action();
        self.emit_event(
            "permission_mode_changed",
            json!({
                "permission_mode": self.current_mode().as_str(),
                "project_timeout_secs": secs,
                "timeout_action": act.as_str(),
            }),
        );
        Ok((secs, act))
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<ManagementEvent> {
        self.events_tx.subscribe()
    }

    pub fn last_event_id(&self) -> u64 {
        self.event_seq.load(Ordering::Relaxed)
    }

    pub fn events_since(&self, last_id: u64) -> Vec<ManagementEvent> {
        let guard = match self.event_history.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        guard
            .iter()
            .filter(|ev| ev.seq > last_id)
            .cloned()
            .collect()
    }

    pub fn emit_event(&self, event_name: &str, data: Value) -> ManagementEvent {
        let seq = self.event_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let ev = ManagementEvent {
            seq,
            event: event_name.to_string(),
            ts: now_unix_ts(),
            data,
        };
        {
            let mut guard = match self.event_history.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if guard.len() >= MANAGEMENT_EVENT_HISTORY_CAP {
                guard.pop_front();
            }
            guard.push_back(ev.clone());
        }
        let _ = self.events_tx.send(ev.clone());
        ev
    }

    pub fn build_snapshot_payload(&self) -> Value {
        let pending = self.list_pending_sync();
        let audit = self.list_audit_sync();
        let rules = self.list_rules_sync();
        json!({
            "permission_mode": self.current_mode().as_str(),
            "project_timeout_secs": self.project_timeout_secs(),
            "timeout_action": self.timeout_action().as_str(),
            "auto_approved_total": self.auto_approved_total.load(Ordering::Relaxed),
            "auto_skipped_total": self.auto_skipped_total.load(Ordering::Relaxed),
            "pending": pending,
            "audit": audit,
            "rules": rules,
            "last_event_id": self.last_event_id(),
            "ts": now_unix_ts(),
        })
    }

    pub fn pending_count_sync(&self) -> usize {
        self.pending.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub async fn pending_count(&self) -> usize {
        self.pending_count_sync()
    }

    pub fn list_pending_sync(&self) -> Vec<PermissionPrompt> {
        let guard = match self.pending.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let mut list: Vec<PermissionPrompt> = guard.values().map(|p| p.prompt.clone()).collect();
        list.sort_by_key(|p| (p.expires_at_ms, p.ts));
        list
    }

    pub async fn list_pending(&self) -> Vec<PermissionPrompt> {
        self.list_pending_sync()
    }

    pub fn get_pending_prompt(&self, prompt_id: &str) -> Option<PermissionPrompt> {
        let guard = match self.pending.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        guard.get(prompt_id).map(|p| p.prompt.clone())
    }

    pub fn list_rules_sync(&self) -> Vec<PermissionRule> {
        let guard = match self.rules.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        guard.clone()
    }

    pub fn evaluate_rules(&self, prompt: &PermissionPrompt) -> Option<PermissionRule> {
        let guard = match self.rules.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        guard
            .iter()
            .find(|rule| rule_matches_prompt(rule, prompt))
            .cloned()
    }

    async fn persist_rules_snapshot(
        &self,
        snapshot: Vec<PermissionRule>,
        rev: u64,
    ) -> Result<(), String> {
        let Some(path) = self.rules_path.clone() else {
            return Ok(());
        };
        let bytes = serde_json::to_vec_pretty(&snapshot)
            .map_err(|e| format!("序列化权限规则失败: {e}"))?;
        let disk_guard = Arc::clone(&self.rules_disk_guard);
        tokio::task::spawn_blocking(move || {
            let mut last_rev = match disk_guard.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if rev < *last_rev {
                return Ok(());
            }
            atomic_write_file(&path, &bytes)?;
            *last_rev = rev;
            Ok(())
        })
        .await
        .map_err(|e| format!("后台持久化权限规则任务异常: {e}"))?
    }

    pub async fn create_rule(&self, input: PermissionRuleInput) -> Result<PermissionRule, String> {
        let rule = validate_rule_input(input, None)?;
        let (snapshot, rev) = {
            let mut guard = match self.rules.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if guard.iter().any(|r| r.id == rule.id) {
                return Err(format!("规则 ID '{}' 已存在", rule.id));
            }
            guard.push(rule.clone());
            sort_rules(&mut guard);
            let rev = self.rules_rev.fetch_add(1, Ordering::SeqCst) + 1;
            (guard.clone(), rev)
        };
        if let Err(err) = self.persist_rules_snapshot(snapshot.clone(), rev).await {
            // Roll back in-memory insertion if disk persistence fails.
            let mut guard = match self.rules.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            guard.retain(|r| r.id != rule.id);
            return Err(err);
        }
        self.emit_event(
            "permission_rules_changed",
            json!({ "action": "created", "rule": rule, "rules": snapshot }),
        );
        Ok(rule)
    }

    pub async fn update_rule(
        &self,
        id: &str,
        input: PermissionRuleInput,
    ) -> Result<Option<PermissionRule>, String> {
        let (updated, prev_snapshot, next_snapshot, rev) = {
            let mut guard = match self.rules.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            let Some(pos) = guard.iter().position(|r| r.id == id) else {
                return Ok(None);
            };
            let existing = guard[pos].clone();
            let updated = validate_rule_input(input, Some(&existing))?;
            let prev_snapshot = guard.clone();
            guard[pos] = updated.clone();
            sort_rules(&mut guard);
            let rev = self.rules_rev.fetch_add(1, Ordering::SeqCst) + 1;
            (updated, prev_snapshot, guard.clone(), rev)
        };
        if let Err(err) = self.persist_rules_snapshot(next_snapshot.clone(), rev).await {
            let mut guard = match self.rules.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            *guard = prev_snapshot;
            return Err(err);
        }
        self.emit_event(
            "permission_rules_changed",
            json!({ "action": "updated", "rule": updated, "rules": next_snapshot }),
        );
        Ok(Some(updated))
    }

    pub async fn delete_rule(&self, id: &str) -> Result<bool, String> {
        let (prev_snapshot, next_snapshot, rev) = {
            let mut guard = match self.rules.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            let prev_len = guard.len();
            let prev_snapshot = guard.clone();
            guard.retain(|r| r.id != id);
            if guard.len() == prev_len {
                return Ok(false);
            }
            let rev = self.rules_rev.fetch_add(1, Ordering::SeqCst) + 1;
            (prev_snapshot, guard.clone(), rev)
        };
        if let Err(err) = self.persist_rules_snapshot(next_snapshot.clone(), rev).await {
            let mut guard = match self.rules.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            *guard = prev_snapshot;
            return Err(err);
        }
        self.emit_event(
            "permission_rules_changed",
            json!({ "action": "deleted", "rule_id": id, "rules": next_snapshot }),
        );
        Ok(true)
    }

    pub fn list_audit_sync(&self) -> Vec<PermissionAuditEntry> {
        let guard = match self.audit_log.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        guard.iter().cloned().collect()
    }

    pub async fn list_audit(&self) -> Vec<PermissionAuditEntry> {
        self.list_audit_sync()
    }

    pub fn query_audit(
        &self,
        filter: &PermissionAuditFilter,
    ) -> (usize, usize, Vec<PermissionAuditEntry>) {
        let all = self.list_audit_sync();
        let total = all.len();
        let dec_f = filter
            .decision
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
            .map(str::to_ascii_lowercase);
        let kind_f = filter
            .kind
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
            .map(str::to_ascii_lowercase);
        let src_f = filter
            .source
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
            .map(str::to_ascii_lowercase);
        let mode_f = filter
            .mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
            .map(str::to_ascii_lowercase);
        let q_f = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let mut items: Vec<PermissionAuditEntry> = all
            .into_iter()
            .filter(|entry| {
                if let Some(ref d) = dec_f {
                    if entry.decision.to_ascii_lowercase() != *d {
                        return false;
                    }
                }
                if let Some(ref k) = kind_f {
                    if entry.kind.to_ascii_lowercase() != *k {
                        return false;
                    }
                }
                if let Some(ref s) = src_f {
                    let src = if entry.decision_source.is_empty() {
                        "auto"
                    } else {
                        entry.decision_source.as_str()
                    };
                    if src.to_ascii_lowercase() != *s {
                        return false;
                    }
                }
                if let Some(ref m) = mode_f {
                    if entry.mode.to_ascii_lowercase() != *m {
                        return false;
                    }
                }
                if let Some(ref q) = q_f {
                    let hay = format!(
                        "{} {} {} {} {} {}",
                        entry.title,
                        entry.summary,
                        entry.reason,
                        entry.targets.join(" "),
                        entry.matched_rule_name.as_deref().unwrap_or(""),
                        entry.session_key.as_deref().unwrap_or("")
                    )
                    .to_ascii_lowercase();
                    if !hay.contains(q) {
                        return false;
                    }
                }
                true
            })
            .collect();

        let filtered = items.len();
        if let Some(limit) = filter.limit.filter(|&n| n > 0) {
            items.truncate(limit);
        }
        (total, filtered, items)
    }

    async fn persist_audit_snapshot(&self, snapshot: Vec<PermissionAuditEntry>, rev: u64) {
        let Some(path) = self.audit_path.clone() else {
            return;
        };
        let Ok(bytes) = serde_json::to_vec_pretty(&snapshot) else {
            return;
        };
        let disk_guard = Arc::clone(&self.audit_disk_guard);
        let _ = tokio::task::spawn_blocking(move || {
            let mut last_rev = match disk_guard.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if rev < *last_rev {
                return;
            }
            if let Err(err) = atomic_write_file(&path, &bytes) {
                warn!("持久化权限审计记录失败: {err}");
                return;
            }
            *last_rev = rev;
        })
        .await;
    }

    pub async fn record_audit(&self, entry: PermissionAuditEntry) {
        if entry.decision == "allow" {
            self.auto_approved_total.fetch_add(1, Ordering::Relaxed);
        } else if entry.decision == "skip" {
            self.auto_skipped_total.fetch_add(1, Ordering::Relaxed);
        }
        let (snapshot, rev) = {
            let mut guard = match self.audit_log.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if guard.len() >= MAX_PERMISSION_AUDIT_HISTORY {
                guard.pop_back();
            }
            guard.push_front(entry.clone());
            let rev = self.audit_rev.fetch_add(1, Ordering::SeqCst) + 1;
            (guard.iter().cloned().collect::<Vec<_>>(), rev)
        };
        self.persist_audit_snapshot(snapshot, rev).await;
        self.emit_event(
            "permission_resolved",
            json!({
                "id": entry.id,
                "audit": entry,
                "pending_count": self.pending_count_sync(),
                "auto_approved_total": self.auto_approved_total.load(Ordering::Relaxed),
                "auto_skipped_total": self.auto_skipped_total.load(Ordering::Relaxed),
            }),
        );
    }

    pub async fn clear_audit(&self) {
        let rev = {
            let mut guard = match self.audit_log.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            guard.clear();
            self.audit_rev.fetch_add(1, Ordering::SeqCst) + 1
        };
        self.persist_audit_snapshot(Vec::new(), rev).await;
        self.emit_event(
            "permission_audit_cleared",
            json!({ "ts": now_unix_ts() }),
        );
    }

    /// Submit an external decision (with optional reason) for a suspended `Project` prompt.
    pub async fn submit_projected_decision_with_reason(
        &self,
        prompt_id: &str,
        decision: PermissionDecision,
        reason: Option<String>,
    ) -> Option<PermissionPrompt> {
        let removed = {
            let mut guard = match self.pending.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            guard.remove(prompt_id)
        };
        if let Some(item) = removed {
            let prompt = item.prompt;
            let _ = item.tx.send(SubmittedDecision { decision, reason });
            Some(prompt)
        } else {
            None
        }
    }

    /// Backward-compatible decision submission helper.
    #[cfg(test)]
    pub async fn submit_projected_decision(
        &self,
        prompt_id: &str,
        decision: PermissionDecision,
    ) -> bool {
        self.submit_projected_decision_with_reason(prompt_id, decision, None)
            .await
            .is_some()
    }

    /// Cancel and remove a suspended `Project` permission prompt (e.g. when the SSE client disconnects).
    pub async fn cancel_projected(&self, prompt_id: &str) -> bool {
        let removed = {
            let mut guard = match self.pending.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            guard.remove(prompt_id)
        };
        if let Some(item) = removed {
            self.emit_event(
                "permission_cancelled",
                json!({
                    "id": item.prompt.id,
                    "title": item.prompt.title,
                    "reason": "请求方已断开，待审批项自动取消",
                    "pending_count": self.pending_count_sync(),
                }),
            );
            true
        } else {
            false
        }
    }

    /// Resolve a detected permission card with full decision metadata (source, reason, matched rule, duration).
    pub async fn resolve_detailed(
        &self,
        effective_mode: PermissionMode,
        mut prompt: PermissionPrompt,
        deadline: Instant,
    ) -> Result<PermissionResolution, BridgeError> {
        let started = Instant::now();
        match effective_mode {
            PermissionMode::Bypass => Ok(PermissionResolution {
                decision: PermissionDecision::Allow,
                decision_source: "auto".to_string(),
                reason: "Bypass 模式自动允许".to_string(),
                matched_rule_id: None,
                matched_rule_name: None,
                duration_ms: 0,
            }),
            PermissionMode::Deny => Ok(PermissionResolution {
                decision: PermissionDecision::Skip,
                decision_source: "auto".to_string(),
                reason: "Deny 模式自动跳过".to_string(),
                matched_rule_id: None,
                matched_rule_name: None,
                duration_ms: 0,
            }),
            PermissionMode::FailFast => Err(BridgeError::Blocked {
                reason: prompt.kind.as_str().to_string(),
                detail: format_blocked_detail(&prompt),
            }),
            PermissionMode::Project => {
                // Step 1: Evaluate persistent directory/kind rules before suspending.
                if let Some(matched) = self.evaluate_rules(&prompt) {
                    let rule_reason = if matched.reason.is_empty() {
                        format!("命中规则「{}」", matched.name)
                    } else {
                        format!("命中规则「{}」: {}", matched.name, matched.reason)
                    };
                    match matched.action {
                        PermissionRuleAction::Allow => {
                            return Ok(PermissionResolution {
                                decision: PermissionDecision::Allow,
                                decision_source: "rule".to_string(),
                                reason: rule_reason,
                                matched_rule_id: Some(matched.id),
                                matched_rule_name: Some(matched.name),
                                duration_ms: started.elapsed().as_millis() as u64,
                            });
                        }
                        PermissionRuleAction::Skip => {
                            return Ok(PermissionResolution {
                                decision: PermissionDecision::Skip,
                                decision_source: "rule".to_string(),
                                reason: rule_reason,
                                matched_rule_id: Some(matched.id),
                                matched_rule_name: Some(matched.name),
                                duration_ms: started.elapsed().as_millis() as u64,
                            });
                        }
                        PermissionRuleAction::Ask => {
                            // Explicitly requires interactive human approval.
                        }
                    }
                }

                // Step 2: Suspend in pending queue with bounded timeout and broadcast SSE event.
                let id = prompt.id.clone();
                let fallback_detail = format_blocked_detail(&prompt);
                let kind_str = prompt.kind.as_str().to_string();
                let configured_secs = if prompt.timeout_secs > 0 {
                    prompt
                        .timeout_secs
                        .clamp(MIN_PROJECT_TIMEOUT_SECS, MAX_PROJECT_TIMEOUT_SECS)
                } else {
                    self.project_timeout_secs()
                };
                let max_wait = Duration::from_secs(configured_secs);
                let remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .min(max_wait);
                let wait_ms = remaining.as_millis() as u64;
                let now_ms = now_unix_ms();
                prompt.timeout_secs = ((wait_ms + 999) / 1000).max(1);
                prompt.expires_at_ms = now_ms.saturating_add(wait_ms);
                prompt.expires_at = prompt.expires_at_ms / 1000;

                let (tx, rx) = oneshot::channel();
                {
                    let mut guard = match self.pending.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    guard.insert(
                        id.clone(),
                        PendingProjectedPermission {
                            prompt: prompt.clone(),
                            tx,
                        },
                    );
                }

                let mut cleanup_guard = PendingPermissionGuard {
                    pending: Arc::clone(&self.pending),
                    id: id.clone(),
                    armed: true,
                };

                self.emit_event(
                    "permission_pending",
                    json!({
                        "prompt": prompt,
                        "pending_count": self.pending_count_sync(),
                    }),
                );

                match tokio::time::timeout(remaining, rx).await {
                    Ok(Ok(submitted)) => {
                        cleanup_guard.disarm();
                        let default_reason = match submitted.decision {
                            PermissionDecision::Allow => "人工审批允许".to_string(),
                            PermissionDecision::Skip => "人工审批跳过/拒绝".to_string(),
                        };
                        let reason = submitted
                            .reason
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .unwrap_or(default_reason);
                        Ok(PermissionResolution {
                            decision: submitted.decision,
                            decision_source: "manual".to_string(),
                            reason,
                            matched_rule_id: None,
                            matched_rule_name: None,
                            duration_ms: started.elapsed().as_millis() as u64,
                        })
                    }
                    Ok(Err(_)) => {
                        {
                            let mut guard = match self.pending.lock() {
                                Ok(g) => g,
                                Err(e) => e.into_inner(),
                            };
                            guard.remove(&id);
                        }
                        cleanup_guard.disarm();
                        Err(BridgeError::Cancelled(format!(
                            "待审批请求已取消: {fallback_detail}"
                        )))
                    }
                    Err(_) => {
                        {
                            let mut guard = match self.pending.lock() {
                                Ok(g) => g,
                                Err(e) => e.into_inner(),
                            };
                            guard.remove(&id);
                        }
                        cleanup_guard.disarm();
                        let elapsed_ms = started.elapsed().as_millis() as u64;
                        match self.timeout_action() {
                            TimeoutAction::Skip => Ok(PermissionResolution {
                                decision: PermissionDecision::Skip,
                                decision_source: "timeout".to_string(),
                                reason: format!(
                                    "等待人工审批超时（{}s），已按策略自动跳过",
                                    prompt.timeout_secs
                                ),
                                matched_rule_id: None,
                                matched_rule_name: None,
                                duration_ms: elapsed_ms,
                            }),
                            TimeoutAction::Block => {
                                let audit = PermissionAuditEntry {
                                    id: prompt.id.clone(),
                                    ts: now_unix_ts(),
                                    session_key: prompt.session_key.clone(),
                                    mode: PermissionMode::Project.as_str().to_string(),
                                    decision: "skip".to_string(),
                                    kind: prompt.kind.as_str().to_string(),
                                    title: prompt.title.clone(),
                                    summary: prompt.summary.clone(),
                                    targets: prompt.targets.clone(),
                                    click_method: "timeout_blocked".to_string(),
                                    decision_source: "timeout".to_string(),
                                    reason: format!(
                                        "等待人工审批超时（{}s），已按策略阻塞终止",
                                        prompt.timeout_secs
                                    ),
                                    matched_rule_id: None,
                                    matched_rule_name: None,
                                    duration_ms: Some(elapsed_ms),
                                };
                                self.record_audit(audit).await;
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
    }

    /// Resolve a detected permission card according to `effective_mode`.
    #[cfg(test)]
    pub async fn resolve(
        &self,
        effective_mode: PermissionMode,
        prompt: PermissionPrompt,
        deadline: Instant,
    ) -> Result<PermissionDecision, BridgeError> {
        self.resolve_detailed(effective_mode, prompt, deadline)
            .await
            .map(|r| r.decision)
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
    let now = now_unix_ts();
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
        ts: now,
        timeout_secs: 0,
        expires_at: 0,
        expires_at_ms: 0,
        simulated: false,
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

    #[test]
    fn path_validation_rejects_traversal_unc_and_relative_and_enforces_boundary() {
        assert_eq!(
            validate_and_normalize_rule_path("e:/Project/GitHub/smallcat/").unwrap(),
            "E:\\Project\\GitHub\\smallcat"
        );
        assert!(validate_and_normalize_rule_path("E:\\Proj\\..\\Secret").is_err());
        assert!(validate_and_normalize_rule_path("\\\\?\\C:\\Windows").is_err());
        assert!(validate_and_normalize_rule_path("\\\\.\\PhysicalDrive0").is_err());
        assert!(validate_and_normalize_rule_path("\\\\server\\share\\dir").is_err());
        assert!(validate_and_normalize_rule_path("relative\\dir").is_err());
        assert!(validate_and_normalize_rule_path("C:relative").is_err());
        assert!(validate_and_normalize_rule_path("E:\\Proj\0bad").is_err());

        assert!(path_matches_prefix("E:\\Proj", "E:\\Proj"));
        assert!(path_matches_prefix("e:\\proj\\sub\\file.rs", "E:\\Proj"));
        assert!(!path_matches_prefix("E:\\Project2\\sub", "E:\\Proj"));
        assert!(path_matches_prefix("E:\\Anything", "E:\\"));
    }

    #[tokio::test]
    async fn broker_resolves_bypass_deny_and_fail_fast() {
        let broker = PermissionBroker::new_in_memory(PermissionMode::Bypass);
        let prompt = build_permission_prompt(
            1,
            Some("sess_1".into()),
            "tab_1",
            "关联文件夹".into(),
            "允许访问以下文件夹： • E:\\Environment\\Python314".into(),
            "允许".into(),
            "跳过".into(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);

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
        let broker = Arc::new(PermissionBroker::new_in_memory(PermissionMode::Project));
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

        let broker_task = Arc::clone(&broker);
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

    #[tokio::test]
    async fn project_rules_priority_multi_target_safety_and_atomic_persistence() {
        let dir = std::env::temp_dir().join(format!("gb_perm_test_{}", Uuid::new_v4().simple()));
        let rules_path = dir.join("permission-rules.json");
        let audit_path = dir.join("permission-audit.json");

        let broker = PermissionBroker::load_or_init(
            PermissionMode::Project,
            Some(rules_path.clone()),
            Some(audit_path.clone()),
        );

        let r_allow = broker
            .create_rule(PermissionRuleInput {
                id: None,
                name: Some("放行安全目录".into()),
                enabled: Some(true),
                priority: Some(20),
                kind: Some("connect_folders".into()),
                path_prefix: Some("E:\\SafeRoot".into()),
                command_pattern: None,
                action: "allow".into(),
                reason: Some("信任工作区".into()),
            })
            .await
            .unwrap();

        let _r_deny = broker
            .create_rule(PermissionRuleInput {
                id: None,
                name: Some("拦截敏感子目录".into()),
                enabled: Some(true),
                priority: Some(10),
                kind: Some("connect_folders".into()),
                path_prefix: Some("E:\\SafeRoot\\Secrets".into()),
                command_pattern: None,
                action: "skip".into(),
                reason: Some("禁止读取密钥目录".into()),
            })
            .await
            .unwrap();

        // Higher-priority skip overrides lower-priority allow
        let p_secret = build_permission_prompt(
            1,
            None,
            "tab",
            "关联文件夹".into(),
            "允许访问以下文件夹： • E:\\SafeRoot\\Secrets\\keys".into(),
            "允许".into(),
            "跳过".into(),
        );
        let res_secret = broker
            .resolve_detailed(
                PermissionMode::Project,
                p_secret,
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(res_secret.decision, PermissionDecision::Skip);
        assert_eq!(res_secret.decision_source, "rule");

        // Mixed safe + unsafe targets must NOT match an allow rule
        let p_mixed = build_permission_prompt(
            2,
            None,
            "tab",
            "关联文件夹".into(),
            "允许访问以下文件夹： • E:\\SafeRoot\\app • C:\\Windows\\System32".into(),
            "允许".into(),
            "跳过".into(),
        );
        assert!(broker.evaluate_rules(&p_mixed).is_none());

        // Safe target matches allow rule
        let p_safe = build_permission_prompt(
            3,
            None,
            "tab",
            "关联文件夹".into(),
            "允许访问以下文件夹： • E:\\SafeRoot\\app".into(),
            "允许".into(),
            "跳过".into(),
        );
        let res_safe = broker
            .resolve_detailed(
                PermissionMode::Project,
                p_safe,
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(res_safe.decision, PermissionDecision::Allow);
        assert_eq!(res_safe.matched_rule_id.as_deref(), Some(r_allow.id.as_str()));

        // Reload from disk verifies atomic persistence
        let reloaded = PermissionBroker::load_or_init(
            PermissionMode::Project,
            Some(rules_path.clone()),
            Some(audit_path.clone()),
        );
        assert_eq!(reloaded.list_rules_sync().len(), 2);
        assert_eq!(reloaded.list_rules_sync()[0].priority, 10);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn project_timeout_auto_skips_and_emits_pending_event() {
        let broker = Arc::new(PermissionBroker::new_in_memory(PermissionMode::Project));
        let mut rx = broker.subscribe_events();
        let prompt = build_permission_prompt(
            0,
            Some("sess-timeout".into()),
            "tab-1",
            "命令执行".into(),
            "Run deploy script".into(),
            "允许".into(),
            "跳过".into(),
        );
        let res = broker
            .resolve_detailed(
                PermissionMode::Project,
                prompt,
                Instant::now() + Duration::from_millis(80),
            )
            .await
            .unwrap();
        assert_eq!(res.decision, PermissionDecision::Skip);
        assert_eq!(res.decision_source, "timeout");
        assert_eq!(broker.pending_count().await, 0);

        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.event, "permission_pending");
    }

    #[tokio::test]
    async fn query_audit_returns_pre_limit_filtered_count() {
        let broker = PermissionBroker::new_in_memory(PermissionMode::Project);
        for (idx, (src, kind)) in [
            ("rule", "connect_folders"),
            ("rule", "connect_folders"),
            ("rule", "connect_folders"),
            ("manual", "run_command"),
        ]
        .into_iter()
        .enumerate()
        {
            broker
                .record_audit(PermissionAuditEntry {
                    id: format!("audit_{idx}"),
                    ts: now_unix_ts(),
                    session_key: None,
                    mode: "project".into(),
                    decision: "allow".into(),
                    kind: kind.into(),
                    title: "test".into(),
                    summary: format!("item {idx}"),
                    targets: Vec::new(),
                    click_method: "simulated".into(),
                    decision_source: src.into(),
                    reason: "ok".into(),
                    matched_rule_id: None,
                    matched_rule_name: None,
                    duration_ms: Some(1),
                })
                .await;
        }

        let (total, filtered, items) = broker.query_audit(&PermissionAuditFilter {
            source: Some("rule".into()),
            kind: Some("connect_folders".into()),
            limit: Some(2),
            ..Default::default()
        });
        assert_eq!(total, 4);
        assert_eq!(filtered, 3);
        assert_eq!(items.len(), 2);
    }
}
