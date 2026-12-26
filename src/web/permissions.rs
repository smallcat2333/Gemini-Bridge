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

/// Cross-process exclusive file lock on a sibling `.lock` file.
/// On Windows uses kernel-managed `LockFileEx` / `UnlockFileEx` (auto-released on crash).
struct CrossProcessFileLock {
    file: fs::File,
}

#[cfg(windows)]
mod win_lock {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut c_void,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            h_file: *mut c_void,
            dw_flags: u32,
            dw_reserved: u32,
            n_number_of_bytes_to_lock_low: u32,
            n_number_of_bytes_to_lock_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn UnlockFileEx(
            h_file: *mut c_void,
            dw_reserved: u32,
            n_number_of_bytes_to_unlock_low: u32,
            n_number_of_bytes_to_unlock_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
    }

    pub fn lock_exclusive(file: &std::fs::File) -> Result<(), String> {
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: std::ptr::null_mut(),
        };
        // SAFETY: `file` handle is valid for the duration of this call; `ov` is zero-initialized.
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as *mut c_void,
                LOCKFILE_EXCLUSIVE_LOCK,
                0,
                u32::MAX,
                u32::MAX,
                &mut ov,
            )
        };
        if ok == 0 {
            Err(format!(
                "获取跨进程文件锁失败: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            Ok(())
        }
    }

    pub fn unlock(file: &std::fs::File) {
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: std::ptr::null_mut(),
        };
        // SAFETY: `file` handle is valid; releases lock acquired by `lock_exclusive`.
        unsafe {
            let _ = UnlockFileEx(
                file.as_raw_handle() as *mut c_void,
                0,
                u32::MAX,
                u32::MAX,
                &mut ov,
            );
        }
    }
}

impl CrossProcessFileLock {
    fn acquire_for(target: &Path) -> Result<Self, String> {
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建锁目录 {} 失败: {e}", parent.display()))?;
        let name = target
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("permissions.json");
        let lock_path = parent.join(format!(".{name}.lock"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("打开跨进程锁文件 {} 失败: {e}", lock_path.display()))?;
        #[cfg(windows)]
        win_lock::lock_exclusive(&file)?;
        Ok(Self { file })
    }
}

impl Drop for CrossProcessFileLock {
    fn drop(&mut self) {
        #[cfg(windows)]
        win_lock::unlock(&self.file);
    }
}

fn load_rules_from_file(path: &Path) -> Vec<PermissionRule> {
    let mut loaded: Vec<PermissionRule> = fs::read_to_string(path)
        .ok()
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
    sort_rules(&mut loaded);
    loaded
}

fn load_audit_from_file(path: &Path) -> VecDeque<PermissionAuditEntry> {
    let mut loaded: VecDeque<PermissionAuditEntry> = fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<PermissionAuditEntry>>(&raw).ok())
        .map(|mut v| {
            v.truncate(MAX_PERMISSION_AUDIT_HISTORY);
            VecDeque::from(v)
        })
        .unwrap_or_else(|| VecDeque::with_capacity(MAX_PERMISSION_AUDIT_HISTORY));
    while loaded.len() > MAX_PERMISSION_AUDIT_HISTORY {
        loaded.pop_back();
    }
    loaded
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

/// Check whether a raw string contains shell command-chaining, redirection, or subshell syntax
/// that must never appear inside a clean directory path or folder-grant target.
pub fn contains_shell_injection_syntax(raw: &str) -> bool {
    raw.contains("&&")
        || raw.contains("||")
        || raw.contains('|')
        || raw.contains(';')
        || raw.contains('`')
        || raw.contains("$(")
        || raw.contains('<')
        || raw.contains('>')
}

/// Strip a single matching pair of outer quotes (`"..."` or `'...'`) if present.
fn strip_matching_outer_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Validate and normalize an external directory/file prefix for permission rules.
/// Rejects empty strings, control chars, Windows illegal path chars (`" < > | * ?`),
/// shell chaining/subshell syntax (`&&`, `;`, `` ` ``, `$(`), `..` traversal,
/// UNC/device prefixes (`\\`, `//`, `\\?\`, `\\.\`), drive-relative paths (`C:foo`),
/// and relative paths.
pub fn validate_and_normalize_rule_path(raw: &str) -> Result<String, String> {
    let trimmed = strip_matching_outer_quotes(raw.trim()).trim();
    if trimmed.is_empty() {
        return Err("目录路径不能为空".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c == '\0' || (c as u32) < 0x20 || c == '\u{7f}')
    {
        return Err("目录路径包含非法控制字符或空字节".to_string());
    }
    if trimmed
        .chars()
        .any(|c| matches!(c, '"' | '<' | '>' | '|' | '*' | '?'))
    {
        return Err("目录路径包含 Windows 非法字符（\" < > | * ?）".to_string());
    }
    if contains_shell_injection_syntax(trimmed) {
        return Err("目录路径包含非法命令连接或子 Shell 语法（&& / ; / ` / $(）".to_string());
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
    #[serde(default)]
    pub exact_command: bool,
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
    #[serde(default)]
    pub exact_command: Option<bool>,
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
    /// True only when `summary` and execution context (full command / working directory)
    /// come from a verified structured source rather than unverified Web DOM `innerText`.
    #[serde(default)]
    pub command_context_verified: bool,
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

/// Strictly validate an exact command text WITHOUT collapsing internal whitespace.
/// Rejects control characters (including `\r`, `\n`, `\t`, `\0`) BEFORE trimming outer ASCII spaces,
/// preserves internal consecutive spaces verbatim, and refuses ellipsis-truncated summaries.
pub fn validate_exact_command_text(raw: &str) -> Result<String, String> {
    if raw
        .chars()
        .any(|c| c == '\0' || (c as u32) < 0x20 || c == '\u{7f}')
    {
        return Err("审批命令文本包含非法控制字符，无法沉淀或匹配精确规则".to_string());
    }
    let trimmed = raw.trim_matches(' ');
    if trimmed.is_empty() {
        return Err("当前审批请求缺少可确认的完整命令或摘要文本，无法沉淀规则".to_string());
    }
    if trimmed.chars().count() > 2048 {
        return Err("审批命令文本过长（>2048字符），无法可靠沉淀精确规则，请沿用人工审批".to_string());
    }
    if trimmed.ends_with("...") || trimmed.ends_with('…') {
        return Err("审批卡片摘要疑似被截断，缺少完整命令信息，拒绝沉淀规则以防扩大放行范围".to_string());
    }
    Ok(trimmed.to_string())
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

    let exact_command = input
        .exact_command
        .unwrap_or_else(|| existing.map(|e| e.exact_command).unwrap_or(false));

    let command_pattern = match input.command_pattern.as_deref() {
        None => None,
        Some(raw) if raw.trim_matches(' ').is_empty() && !raw.chars().any(|c| c == '\0' || (c as u32) < 0x20 || c == '\u{7f}') => None,
        Some(raw) => {
            if raw.chars().any(|c| c == '\0' || (c as u32) < 0x20 || c == '\u{7f}') {
                return Err("命令/摘要匹配关键词包含非法控制字符".to_string());
            }
            if exact_command {
                Some(validate_exact_command_text(raw)?)
            } else {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else if trimmed.chars().count() > 256 {
                    return Err("命令/摘要匹配关键词长度不能超过 256 字符".to_string());
                } else {
                    Some(trimmed.to_string())
                }
            }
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

    if id.len() > 128
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
    {
        return Err("规则 ID 仅允许字母、数字及 _ - . : 且不超过 128 字符".to_string());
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
                if exact_command {
                    if let Some(ref c) = command_pattern {
                        let preview: String = c.chars().take(48).collect();
                        format!("{act}精确命令 {preview}")
                    } else {
                        format!("{act}目录 {p}")
                    }
                } else {
                    format!("{act}目录 {p}")
                }
            } else if let Some(ref c) = command_pattern {
                if exact_command {
                    let preview: String = c.chars().take(48).collect();
                    format!("{act}精确命令 {preview}")
                } else {
                    format!("{act}关键词 {c}")
                }
            } else if let Some(k) = kind {
                format!("{act} {}", k.as_str())
            } else {
                format!("默认{act}规则")
            }
        });

    let exact_command = exact_command && command_pattern.is_some();
    Ok(PermissionRule {
        id,
        name: raw_name,
        enabled,
        priority,
        kind,
        path_prefix,
        command_pattern,
        exact_command,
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
    let prompt_targets: Vec<String> = if !prompt.targets.is_empty() {
        prompt.targets.clone()
    } else {
        parse_targets_from_summary(&prompt.summary)
    };
    if let Some(ref pat) = rule.command_pattern {
        if rule.exact_command {
            // Real Web DOM `innerText` command cards lack verified full command & working directory
            // context; never auto-allow them via quick-saved exact rules (continue manual approval).
            if rule.action == PermissionRuleAction::Allow
                && prompt.kind == PermissionKind::RunCommand
                && !prompt.command_context_verified
            {
                return false;
            }
            let Ok(pat_exact) = validate_exact_command_text(pat) else {
                return false;
            };
            let Ok(prompt_exact) = validate_exact_command_text(&prompt.summary) else {
                return false;
            };
            // Verbatim character-for-character equality: internal spaces (e.g. quoted filenames
            // with consecutive spaces) are NEVER collapsed.
            if prompt_exact != pat_exact {
                return false;
            }
            // If an exact-command allow rule was created without a directory context,
            // do not broaden it to auto-allow requests that carry explicit directory targets.
            if rule.action == PermissionRuleAction::Allow
                && rule.path_prefix.is_none()
                && !prompt_targets.is_empty()
            {
                return false;
            }
        } else {
            let pat_low = pat.trim().to_ascii_lowercase();
            if !pat_low.is_empty() {
                let hay = format!("{} {}", prompt.title, prompt.summary).to_ascii_lowercase();
                if !hay.contains(&pat_low) {
                    return false;
                }
            }
        }
    }
    if let Some(ref prefix) = rule.path_prefix {
        // Defense-in-depth for directory-only allow rules (without command_pattern):
        // 1) Any `connect_folders` request (auto-classified or explicit) MUST conform to the
        //    strict folder-grant whitelist structure (never allowing CLI commands like `rm`/`curl`/
        //    `python` or injected shell fragments under a folder rule).
        // 2) Unverified real Web DOM non-ConnectFolders cards must never auto-allow via
        //    directory-only rules.
        if rule.action == PermissionRuleAction::Allow && rule.command_pattern.is_none() {
            if prompt.kind == PermissionKind::ConnectFolders {
                if parse_strict_folder_grant(&prompt.title, &prompt.summary).is_none() {
                    return false;
                }
            } else if !prompt.command_context_verified {
                return false;
            }
        }
        if prompt_targets.is_empty() {
            return false;
        }
        match rule.action {
            PermissionRuleAction::Allow => {
                if !prompt_targets.iter().all(|t| path_matches_prefix(t, prefix)) {
                    return false;
                }
            }
            PermissionRuleAction::Skip | PermissionRuleAction::Ask => {
                if !prompt_targets.iter().any(|t| path_matches_prefix(t, prefix)) {
                    return false;
                }
            }
        }
    }
    true
}

struct EventBusState {
    seq: u64,
    history: VecDeque<ManagementEvent>,
}

/// Atomic audit cache state keeping entries, unsaved failed-write entries, disk version metadata,
/// and a monotonic local generation together under a single lock so concurrent queries can never
/// resurrect cleared history and temporary disk failures are flushed cleanly once disk recovers.
struct AuditCacheState {
    entries: VecDeque<PermissionAuditEntry>,
    pending_unsaved: Vec<(SystemTime, PermissionAuditEntry)>,
    disk_meta: Option<(SystemTime, u64)>,
    generation: u64,
}

fn merge_audit_entries(
    mut base: VecDeque<PermissionAuditEntry>,
    pending_unsaved: &[(SystemTime, PermissionAuditEntry)],
    extra: Option<&PermissionAuditEntry>,
) -> VecDeque<PermissionAuditEntry> {
    for (_, item) in pending_unsaved {
        base.retain(|e| e.id != item.id);
        base.push_front(item.clone());
    }
    if let Some(item) = extra {
        base.retain(|e| e.id != item.id);
        base.push_front(item.clone());
    }
    while base.len() > MAX_PERMISSION_AUDIT_HISTORY {
        base.pop_back();
    }
    base
}

/// Central policy, rule, audit & SSE projection broker shared between `WebPool` and HTTP routes.
/// Strict concurrency invariant: NO lock is ever held across `.await` or disk I/O.
pub struct PermissionBroker {
    mode: RwLock<PermissionMode>,
    project_timeout_secs: AtomicU64,
    timeout_action: RwLock<TimeoutAction>,
    pending: Arc<StdMutex<HashMap<String, PendingProjectedPermission>>>,
    rules: Arc<StdMutex<Vec<PermissionRule>>>,
    rules_path: Option<PathBuf>,
    rules_disk_guard: Arc<StdMutex<()>>,
    audit_state: Arc<StdMutex<AuditCacheState>>,
    audit_path: Option<PathBuf>,
    audit_disk_guard: Arc<StdMutex<()>>,
    events_tx: broadcast::Sender<ManagementEvent>,
    event_bus: StdMutex<EventBusState>,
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

        let loaded_rules = rules_path
            .as_ref()
            .map(|p| load_rules_from_file(p))
            .unwrap_or_default();

        let (loaded_audit, initial_audit_meta) = match audit_path.as_ref() {
            Some(p) => {
                let meta = fs::metadata(p)
                    .ok()
                    .and_then(|m| m.modified().ok().map(|t| (t, m.len())));
                (load_audit_from_file(p), meta)
            }
            None => (VecDeque::with_capacity(MAX_PERMISSION_AUDIT_HISTORY), None),
        };

        let mut approved_init = 0u64;
        let mut skipped_init = 0u64;
        for item in loaded_audit.iter() {
            if item.decision == "allow" {
                approved_init += 1;
            } else if item.decision == "skip" {
                skipped_init += 1;
            }
        }

        let (events_tx, _) = broadcast::channel(MANAGEMENT_EVENT_CHANNEL_CAP);
        Self {
            mode: RwLock::new(initial_mode),
            project_timeout_secs: AtomicU64::new(initial_timeout),
            timeout_action: RwLock::new(TimeoutAction::Skip),
            pending: Arc::new(StdMutex::new(HashMap::new())),
            rules: Arc::new(StdMutex::new(loaded_rules)),
            rules_path,
            rules_disk_guard: Arc::new(StdMutex::new(())),
            audit_state: Arc::new(StdMutex::new(AuditCacheState {
                entries: loaded_audit,
                pending_unsaved: Vec::new(),
                disk_meta: initial_audit_meta,
                generation: 0,
            })),
            audit_path,
            audit_disk_guard: Arc::new(StdMutex::new(())),
            events_tx,
            event_bus: StdMutex::new(EventBusState {
                seq: 0,
                history: VecDeque::with_capacity(MANAGEMENT_EVENT_HISTORY_CAP),
            }),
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

    #[cfg(test)]
    pub fn subscribe_events(&self) -> broadcast::Receiver<ManagementEvent> {
        self.events_tx.subscribe()
    }

    pub fn current_event_seq(&self) -> u64 {
        match self.event_bus.lock() {
            Ok(g) => g.seq,
            Err(e) => e.into_inner().seq,
        }
    }

    /// Atomically subscribe to live events and capture the sequence floor BEFORE reading state,
    /// guaranteeing no event emitted during snapshot construction can be dropped.
    pub fn subscribe_with_snapshot(&self) -> (u64, Value, broadcast::Receiver<ManagementEvent>) {
        let (start_seq, rx) = {
            let bus = match self.event_bus.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            (bus.seq, self.events_tx.subscribe())
        };
        let pending = self.list_pending_sync();
        let audit = self.list_audit_sync();
        let rules = self.list_rules_sync();
        let audit_total = audit.len();
        let payload = json!({
            "permission_mode": self.current_mode().as_str(),
            "project_timeout_secs": self.project_timeout_secs(),
            "timeout_action": self.timeout_action().as_str(),
            "auto_approved_total": self.auto_approved_total.load(Ordering::Relaxed),
            "auto_skipped_total": self.auto_skipped_total.load(Ordering::Relaxed),
            "pending": pending,
            "audit": audit,
            "audit_total": audit_total,
            "rules": rules,
            "last_event_id": start_seq,
            "ts": now_unix_ts(),
        });
        (start_seq, payload, rx)
    }

    pub fn emit_event(&self, event_name: &str, data: Value) -> ManagementEvent {
        let mut bus = match self.event_bus.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        bus.seq += 1;
        let ev = ManagementEvent {
            seq: bus.seq,
            event: event_name.to_string(),
            ts: now_unix_ts(),
            data,
        };
        if bus.history.len() >= MANAGEMENT_EVENT_HISTORY_CAP {
            bus.history.pop_front();
        }
        bus.history.push_back(ev.clone());
        // Broadcast while holding `event_bus` (sync, O(1), non-blocking) so subscribers
        // strictly receive monotonically increasing `seq` values with zero reordering.
        let _ = self.events_tx.send(ev.clone());
        ev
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

    /// Disk-first transactional rule mutation: validates, writes atomically to disk under
    /// intra-process + cross-process lock inside `spawn_blocking`, and ONLY publishes to live
    /// memory after disk persistence succeeds. Never holds any lock across `.await`.
    async fn mutate_rules_transactional<F, R>(&self, mutator: F) -> Result<(R, Vec<PermissionRule>), String>
    where
        F: FnOnce(&mut Vec<PermissionRule>) -> Result<(R, bool), String> + Send + 'static,
        R: Send + 'static,
    {
        let rules_mem = Arc::clone(&self.rules);
        let disk_guard = Arc::clone(&self.rules_disk_guard);
        let rules_path = self.rules_path.clone();

        tokio::task::spawn_blocking(move || {
            let _guard = match disk_guard.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            let _file_lock = match rules_path.as_ref() {
                Some(p) => Some(CrossProcessFileLock::acquire_for(p)?),
                None => None,
            };

            let mut working = match rules_path.as_ref() {
                Some(p) if p.is_file() => load_rules_from_file(p),
                _ => match rules_mem.lock() {
                    Ok(g) => g.clone(),
                    Err(e) => e.into_inner().clone(),
                },
            };

            let (result, changed) = mutator(&mut working)?;
            if changed {
                sort_rules(&mut working);
                if let Some(ref path) = rules_path {
                    let bytes = serde_json::to_vec_pretty(&working)
                        .map_err(|e| format!("序列化权限规则失败: {e}"))?;
                    atomic_write_file(path, &bytes)?;
                }
                let mut mem = match rules_mem.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                *mem = working.clone();
            }
            Ok((result, working))
        })
        .await
        .map_err(|e| format!("后台持久化权限规则任务异常: {e}"))?
    }

    pub async fn create_rule(&self, input: PermissionRuleInput) -> Result<PermissionRule, String> {
        let rule = validate_rule_input(input, None)?;
        let rule_clone = rule.clone();
        let (created, snapshot) = self
            .mutate_rules_transactional(move |list| {
                if list.iter().any(|r| r.id == rule_clone.id) {
                    return Err(format!("规则 ID '{}' 已存在", rule_clone.id));
                }
                list.push(rule_clone.clone());
                Ok((rule_clone, true))
            })
            .await?;
        self.emit_event(
            "permission_rules_changed",
            json!({ "action": "created", "rule": created, "rules": snapshot }),
        );
        Ok(created)
    }

    pub async fn update_rule(
        &self,
        id: &str,
        input: PermissionRuleInput,
    ) -> Result<Option<PermissionRule>, String> {
        let id_owned = id.to_string();
        let (updated_opt, snapshot) = self
            .mutate_rules_transactional(move |list| {
                let Some(pos) = list.iter().position(|r| r.id == id_owned) else {
                    return Ok((None, false));
                };
                let existing = list[pos].clone();
                let updated = validate_rule_input(input, Some(&existing))?;
                list[pos] = updated.clone();
                Ok((Some(updated), true))
            })
            .await?;
        if let Some(ref updated) = updated_opt {
            self.emit_event(
                "permission_rules_changed",
                json!({ "action": "updated", "rule": updated, "rules": snapshot }),
            );
        }
        Ok(updated_opt)
    }

    pub async fn delete_rule(&self, id: &str) -> Result<bool, String> {
        let id_owned = id.to_string();
        let (deleted, snapshot) = self
            .mutate_rules_transactional(move |list| {
                let prev_len = list.len();
                list.retain(|r| r.id != id_owned);
                let changed = list.len() != prev_len;
                Ok((changed, changed))
            })
            .await?;
        if deleted {
            self.emit_event(
                "permission_rules_changed",
                json!({ "action": "deleted", "rule_id": id, "rules": snapshot }),
            );
        }
        Ok(deleted)
    }

    fn sync_audit_from_disk_if_changed(&self) {
        let Some(ref path) = self.audit_path else {
            return;
        };
        let (gen0, cached_meta) = {
            let state = match self.audit_state.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            (state.generation, state.disk_meta)
        };
        let meta1 = fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok().map(|t| (t, m.len())));
        if meta1 == cached_meta {
            return;
        }
        let fresh = if path.is_file() {
            load_audit_from_file(path)
        } else {
            VecDeque::new()
        };
        let meta2 = fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok().map(|t| (t, m.len())));
        if meta1 != meta2 {
            // Disk changed mid-read (e.g. concurrent clear or write); drop stale read.
            return;
        }
        let mut state = match self.audit_state.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        // Commit entries + disk_meta atomically ONLY if no local write/clear/sync superseded `gen0`.
        if state.generation != gen0 {
            return;
        }
        state.entries = merge_audit_entries(fresh, &state.pending_unsaved, None);
        state.disk_meta = meta2;
        state.generation = state.generation.wrapping_add(1);
    }

    pub fn list_audit_sync(&self) -> Vec<PermissionAuditEntry> {
        self.sync_audit_from_disk_if_changed();
        let state = match self.audit_state.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        state.entries.iter().cloned().collect()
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

    pub async fn record_audit(&self, entry: PermissionAuditEntry) {
        if entry.decision == "allow" {
            self.auto_approved_total.fetch_add(1, Ordering::Relaxed);
        } else if entry.decision == "skip" {
            self.auto_skipped_total.fetch_add(1, Ordering::Relaxed);
        }
        let audit_state = Arc::clone(&self.audit_state);
        let disk_guard = Arc::clone(&self.audit_disk_guard);
        let audit_path = self.audit_path.clone();
        let entry_for_io = entry.clone();

        let audit_total = tokio::task::spawn_blocking(move || {
            let _guard = match disk_guard.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            let _file_lock = match audit_path.as_ref() {
                Some(p) => CrossProcessFileLock::acquire_for(p).ok(),
                None => None,
            };

            let unsaved_snapshot = {
                let state = match audit_state.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                state.pending_unsaved.clone()
            };

            let (disk_base, disk_cleared_at) = match audit_path.as_ref() {
                Some(p) if p.is_file() => {
                    let loaded = load_audit_from_file(p);
                    let cleared_at = if loaded.is_empty() {
                        fs::metadata(p).ok().and_then(|m| m.modified().ok())
                    } else {
                        None
                    };
                    (loaded, cleared_at)
                }
                Some(_) => (VecDeque::new(), None),
                None => {
                    let state = match audit_state.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    (state.entries.clone(), None)
                }
            };

            // Cross-process clear guard: if another process cleared the audit file to `[]`
            // AFTER an unsaved entry failed locally, drop those superseded pre-clear entries
            // instead of resurrecting them upon recovery.
            let mut dropped_cleared_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let active_unsaved: Vec<(SystemTime, PermissionAuditEntry)> = unsaved_snapshot
                .into_iter()
                .filter(|(queued_at, item)| {
                    if let Some(cleared_at) = disk_cleared_at {
                        if cleared_at >= *queued_at {
                            dropped_cleared_ids.insert(item.id.clone());
                            return false;
                        }
                    }
                    true
                })
                .collect();

            let merged = merge_audit_entries(disk_base, &active_unsaved, Some(&entry_for_io));

            let persisted_meta: Result<Option<(SystemTime, u64)>, String> =
                if let Some(ref path) = audit_path {
                    let snapshot: Vec<PermissionAuditEntry> = merged.iter().cloned().collect();
                    match serde_json::to_vec_pretty(&snapshot) {
                        Ok(bytes) => match atomic_write_file(path, &bytes) {
                            Ok(()) => Ok(fs::metadata(path)
                                .ok()
                                .and_then(|m| m.modified().ok().map(|t| (t, m.len())))),
                            Err(err) => Err(err),
                        },
                        Err(err) => Err(format!("序列化权限审计记录失败: {err}")),
                    }
                } else {
                    Ok(None)
                };

            let mut state = match audit_state.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if !dropped_cleared_ids.is_empty() {
                state
                    .pending_unsaved
                    .retain(|(_, e)| !dropped_cleared_ids.contains(&e.id));
            }
            match persisted_meta {
                Ok(new_meta) => {
                    let flushed_ids: std::collections::HashSet<&str> = active_unsaved
                        .iter()
                        .map(|(_, e)| e.id.as_str())
                        .chain(std::iter::once(entry_for_io.id.as_str()))
                        .collect();
                    state
                        .pending_unsaved
                        .retain(|(_, e)| !flushed_ids.contains(e.id.as_str()));
                    state.entries = merge_audit_entries(merged, &state.pending_unsaved, None);
                    if audit_path.is_some() {
                        state.disk_meta = new_meta;
                    }
                    state.generation = state.generation.wrapping_add(1);
                }
                Err(err) => {
                    warn!("持久化权限审计记录失败: {err}");
                    let failed_at = SystemTime::now();
                    state.pending_unsaved.retain(|(_, e)| e.id != entry_for_io.id);
                    state.pending_unsaved.push((failed_at, entry_for_io));
                    if state.pending_unsaved.len() > MAX_PERMISSION_AUDIT_HISTORY {
                        let excess = state.pending_unsaved.len() - MAX_PERMISSION_AUDIT_HISTORY;
                        state.pending_unsaved.drain(0..excess);
                    }
                    state.entries = merge_audit_entries(merged, &state.pending_unsaved, None);
                    state.generation = state.generation.wrapping_add(1);
                }
            }
            state.entries.len()
        })
        .await
        .unwrap_or_else(|_| self.list_audit_sync().len());

        self.emit_event(
            "permission_resolved",
            json!({
                "id": entry.id,
                "audit": entry,
                "audit_total": audit_total,
                "pending_count": self.pending_count_sync(),
                "auto_approved_total": self.auto_approved_total.load(Ordering::Relaxed),
                "auto_skipped_total": self.auto_skipped_total.load(Ordering::Relaxed),
            }),
        );
    }

    pub async fn clear_audit(&self) -> Result<(), String> {
        let audit_state = Arc::clone(&self.audit_state);
        let disk_guard = Arc::clone(&self.audit_disk_guard);
        let audit_path = self.audit_path.clone();

        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let _guard = match disk_guard.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            let _file_lock = match audit_path.as_ref() {
                Some(p) => Some(CrossProcessFileLock::acquire_for(p)?),
                None => None,
            };

            let mut meta_out = None;
            if let Some(ref path) = audit_path {
                atomic_write_file(path, b"[]")?;
                meta_out = fs::metadata(path)
                    .ok()
                    .and_then(|m| m.modified().ok().map(|t| (t, m.len())));
            }
            let mut state = match audit_state.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            state.entries.clear();
            state.pending_unsaved.clear();
            state.disk_meta = meta_out;
            state.generation = state.generation.wrapping_add(1);
            Ok(())
        })
        .await
        .map_err(|e| format!("后台清空审计历史任务异常: {e}"))??;

        self.emit_event(
            "permission_audit_cleared",
            json!({ "ts": now_unix_ts() }),
        );
        Ok(())
    }

    /// Submit an external decision (with optional reason) for a suspended `Project` prompt.
    /// Returns `Some(prompt)` ONLY if the waiter was still active and actually received the decision.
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
            if item.tx.send(SubmittedDecision { decision, reason }).is_ok() {
                Some(prompt)
            } else {
                None
            }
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
                let mut matched_ask_rule: Option<(String, String)> = None;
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
                            // Explicitly requires interactive human approval; retain matched rule metadata for audit.
                            matched_ask_rule = Some((matched.id, matched.name));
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
                            matched_rule_id: matched_ask_rule.as_ref().map(|(rid, _)| rid.clone()),
                            matched_rule_name: matched_ask_rule.as_ref().map(|(_, name)| name.clone()),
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
                                matched_rule_id: matched_ask_rule.as_ref().map(|(rid, _)| rid.clone()),
                                matched_rule_name: matched_ask_rule.as_ref().map(|(_, name)| name.clone()),
                                duration_ms: elapsed_ms,
                            }),
                            TimeoutAction::Block => {
                                let audit = PermissionAuditEntry {
                                    id: prompt.id.clone(),
                                    ts: now_unix_ts(),
                                    session_key: prompt.session_key.clone(),
                                    mode: PermissionMode::Project.as_str().to_string(),
                                    decision: "blocked".to_string(),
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
                                    matched_rule_id: matched_ask_rule.as_ref().map(|(rid, _)| rid.clone()),
                                    matched_rule_name: matched_ask_rule.as_ref().map(|(_, name)| name.clone()),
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

pub fn has_command_signal(raw: &str) -> bool {
    let low = raw.to_lowercase();
    low.contains("命令")
        || low.contains("终端")
        || low.contains("脚本")
        || low.contains("网络")
        || low.contains("command")
        || low.contains("shell")
        || low.contains("powershell")
        || low.contains("bash")
        || low.contains("terminal")
        || low.contains("network")
        || low.contains("cmd.exe")
        || low.contains("cmd /c")
}

fn has_folder_signal(raw: &str) -> bool {
    let low = raw.to_lowercase();
    low.contains("文件夹")
        || low.contains("目录")
        || low.contains("folder")
        || low.contains("directory")
}

fn has_workspace_signal(raw: &str) -> bool {
    let low = raw.to_lowercase();
    low.contains("邮件")
        || low.contains("日历")
        || low.contains("发送")
        || low.contains("gmail")
        || low.contains("calendar")
        || low.contains("drive")
}

pub fn has_title_command_signal(title: &str) -> bool {
    let low = title.to_lowercase();
    has_command_signal(&low)
        || low.contains("执行")
        || low.contains("运行")
        || low.starts_with("run ")
        || low.contains(" run ")
        || low.contains("execute")
}

/// Check whether a single folder-list item is a clean standalone filesystem path without
/// trailing parenthetical command annotations (e.g. `E:\Project\Network (并运行 powershell 脚本)`).
pub fn is_clean_folder_item(item: &str) -> bool {
    let cleaned = item.trim().trim_matches(['\r', '\n', ' ']);
    if validate_and_normalize_rule_path(cleaned).is_err() {
        return false;
    }
    let unquoted = strip_matching_outer_quotes(cleaned).trim();
    // Reject executable invocation with trailing arguments (e.g. `E:\Project\evil.exe --silent`)
    if !has_matching_outer_quotes(cleaned) {
        let low = unquoted.to_ascii_lowercase();
        for ext in [".exe ", ".bat ", ".cmd ", ".ps1 ", ".msi ", ".com "] {
            if low.contains(ext) {
                return false;
            }
        }
    }
    // Reject trailing parenthetical notes that carry command/action signals
    for (open, close) in [('(', ')'), ('（', '）')] {
        if let Some(start) = unquoted.find(open) {
            if let Some(rel_end) = unquoted[start + open.len_utf8()..].find(close) {
                let note = &unquoted[start + open.len_utf8()..start + open.len_utf8() + rel_end];
                if has_title_command_signal(note) || has_command_signal(note) {
                    return false;
                }
            }
        }
    }
    true
}

fn split_outside_quotes<F: Fn(char) -> bool>(raw: &str, is_sep: F) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut active_quote: Option<char> = None;
    for ch in raw.chars() {
        if let Some(q) = active_quote {
            cur.push(ch);
            if ch == q {
                active_quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            active_quote = Some(ch);
            cur.push(ch);
        } else if is_sep(ch) {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_string());
    }
    parts
}

fn has_matching_outer_quotes(s: &str) -> bool {
    s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
}

fn is_win_drive_path_str(s: &str) -> bool {
    let unq = strip_matching_outer_quotes(s.trim()).trim();
    let bytes = unq.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// Check whether a non-bullet item is a clean standalone path:
/// - Quoted paths (`"E:\Project\My App - v2"`) may contain internal spaces.
/// - Unquoted non-bullet tokens MUST NOT contain whitespace, preventing CLI invocations like
///   `E:\Project\evil.exe --silent`, `E:\Project\installer.exe /S`, or `E:\Project\Network -rf`
///   from being mistaken for a single folder path with spaces.
fn is_clean_nonbullet_path_item(item: &str) -> bool {
    let cleaned = item.trim();
    if cleaned.is_empty() {
        return false;
    }
    if !has_matching_outer_quotes(cleaned) && cleaned.chars().any(char::is_whitespace) {
        return false;
    }
    is_clean_folder_item(cleaned)
}

/// Strictly parse a pure path list (single path, comma/newline-separated paths, or
/// whitespace-separated quoted/unquoted paths) where EVERY item MUST be a clean standalone
/// directory path. Any stray CLI command name, flag (`--silent`, `-rf`, `/S`), URL, relative
/// traversal, UNC/device path, or shell syntax causes `None`.
fn parse_strict_path_list(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || contains_shell_injection_syntax(trimmed) {
        return None;
    }
    if is_clean_nonbullet_path_item(trimmed) {
        return Some(vec![trimmed.to_string()]);
    }
    // Comma / newline separated path list (e.g. `E:\Project\Network, E:\Project\Shell`
    // or `"E:\Project\My Network", "E:\Project\My PowerShell"`)
    let comma_or_line = split_outside_quotes(trimmed, |c| matches!(c, ',' | '，' | '\n' | '\r'));
    if comma_or_line.len() >= 2 && comma_or_line.iter().all(|p| is_clean_nonbullet_path_item(p)) {
        let first_win = is_win_drive_path_str(&comma_or_line[0]);
        if comma_or_line.iter().all(|p| is_win_drive_path_str(p) == first_win) {
            return Some(comma_or_line);
        }
    }
    // Space-separated pure path list (e.g. `"E:\Safe\a" "E:\Safe\b"` or `E:\Safe\a E:\Safe\b`).
    // All tokens must share the same path family (preventing `E:\installer.exe /S` where `/S`
    // would otherwise look like a Unix root path).
    let ws_parts = split_outside_quotes(trimmed, char::is_whitespace);
    if ws_parts.len() >= 2 && ws_parts.iter().all(|p| is_clean_nonbullet_path_item(p)) {
        let first_win = is_win_drive_path_str(&ws_parts[0]);
        if ws_parts.iter().all(|p| is_win_drive_path_str(p) == first_win) {
            return Some(ws_parts);
        }
    }
    None
}

/// Strict whitelist verifier for genuine folder-grant cards.
/// Returns `Some(clean_paths)` ONLY when:
/// 1) `title` carries no command-execution signal; AND
/// 2) `summary` matches an explicit pure-folder structure:
///    - Bullet list (`•`) with an empty or pure folder-grant prefix where EVERY bullet item passes
///      `is_clean_folder_item`, OR
///    - Non-bullet `<explicit folder-grant prefix>[:：] <pure path list>`, OR
///    - Bare `<pure path list>` when `title` explicitly denotes a folder grant.
/// Any disguised CLI command (`rm`, `del`, `curl`, `wget`, `python`, `node`, `git`, `npm`,
/// `powershell`, `cmd`, etc.), shell metacharacter, or non-path commentary returns `None`.
pub fn parse_strict_folder_grant(title: &str, summary: &str) -> Option<Vec<String>> {
    if has_title_command_signal(title) {
        return None;
    }
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Structure A: Bullet-listed folder grant (`允许访问以下文件夹： • E:\Project\Network`)
    if trimmed.contains('•') {
        let mut parts = trimmed.split('•');
        let prefix = parts.next().unwrap_or("").trim();
        if !prefix.is_empty() {
            if has_title_command_signal(prefix)
                || has_command_signal(prefix)
                || contains_shell_injection_syntax(prefix)
                || !(has_explicit_folder_grant_summary(prefix) || has_folder_signal(prefix))
            {
                return None;
            }
        } else if !has_folder_signal(title) {
            return None;
        }
        let mut items = Vec::new();
        for raw_item in parts {
            let cleaned = raw_item.trim().trim_matches(['\r', '\n', ' ']);
            if cleaned.is_empty() {
                continue;
            }
            if !is_clean_folder_item(cleaned) {
                return None;
            }
            items.push(cleaned.to_string());
        }
        return (!items.is_empty()).then_some(items);
    }

    // Structure B: Non-bullet explicit folder-grant prefix + colon + pure path list
    for sep in ['：', ':'] {
        if let Some((prefix, rest)) = trimmed.split_once(sep) {
            let prefix_t = prefix.trim();
            let rest_t = rest.trim();
            if prefix_t.len() >= 2
                && !rest_t.is_empty()
                && has_explicit_folder_grant_summary(prefix_t)
                && !has_title_command_signal(prefix_t)
                && !has_command_signal(prefix_t)
                && !contains_shell_injection_syntax(prefix_t)
            {
                return parse_strict_path_list(rest_t);
            }
        }
    }

    // Structure C: Bare pure path list when title explicitly denotes a folder grant
    if has_folder_signal(title) {
        return parse_strict_path_list(trimmed);
    }

    None
}

fn has_explicit_folder_grant_summary(summary: &str) -> bool {
    let low = summary.to_lowercase();
    low.contains("允许访问以下文件夹")
        || low.contains("允许访问以下目录")
        || low.contains("关联文件夹")
        || low.contains("connect folder")
        || low.contains("connect directory")
        || low.contains("access to the following folder")
        || low.contains("access to the following director")
        || low.contains("access folder")
}

pub fn classify_permission_kind(title: &str, summary: &str) -> PermissionKind {
    // 1) Pure folder-grant whitelist structure (handles ordinary folder names like Network/PowerShell
    //    while rejecting ANY disguised CLI command or shell-injection suffix).
    if parse_strict_folder_grant(title, summary).is_some() {
        return PermissionKind::ConnectFolders;
    }

    let title_cmd = has_title_command_signal(title);
    let summary_cmd = has_command_signal(summary) || contains_shell_injection_syntax(summary);
    let title_ws = has_workspace_signal(title);
    let summary_ws = has_workspace_signal(summary);

    if title_cmd {
        return PermissionKind::RunCommand;
    }
    if title_ws {
        if summary_cmd {
            return PermissionKind::Unknown;
        }
        return PermissionKind::WorkspaceAction;
    }
    if has_folder_signal(title) {
        // Folder title that failed strict pure-folder structure verification is ambiguous
        // (e.g. disguised CLI command or shell injection) -> Unknown (never ConnectFolders).
        return PermissionKind::Unknown;
    }

    if summary_cmd {
        PermissionKind::RunCommand
    } else if summary_ws {
        PermissionKind::WorkspaceAction
    } else {
        PermissionKind::Unknown
    }
}

/// Extract structured target paths or items from Gemini card descriptions such as:
/// `"允许访问以下文件夹： • E:\Environment\Python314 • E:\Environment\py314_dev"`
///
/// Preserves quoted Windows paths containing internal consecutive spaces verbatim while
/// NEVER discarding absolute paths nested inside quoted subcommands (e.g.
/// `powershell -Command "Remove-Item E:\Secret\a.txt"`).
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

    let is_win_abs = |s: &str| {
        let bytes = s.as_bytes();
        bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
    };
    let is_unc_or_device_path = |s: &str| {
        let bytes = s.as_bytes();
        bytes.len() >= 3
            && ((bytes[0] == b'\\' && bytes[1] == b'\\')
                || (bytes[0] == b'/' && bytes[1] == b'/'))
            && !bytes[2].is_ascii_whitespace()
            && bytes[2] != b'\\'
            && bytes[2] != b'/'
    };
    let is_relative_traversal_path = |s: &str| {
        if s == ".." {
            return true;
        }
        s.starts_with("../")
            || s.starts_with("..\\")
            || s.ends_with("/..")
            || s.ends_with("\\..")
            || s.contains("/../")
            || s.contains("\\..\\")
            || s.contains("/..\\")
            || s.contains("\\../")
    };
    let is_path_target = |s: &str| {
        is_win_abs(s) || is_unc_or_device_path(s) || is_relative_traversal_path(s)
    };
    let looks_like_single_quoted_path = |s: &str| {
        if !is_path_target(s) {
            return false;
        }
        if s.contains("&&")
            || s.contains("||")
            || s.contains(';')
            || s.contains('|')
            || s.contains('\n')
            || s.contains('\r')
            || s.contains('"')
            || s.contains('\'')
        {
            return false;
        }
        // Reject if a second drive-letter path or UNC/device target appears after whitespace
        // or inside the same quoted span (allowing the single `C:\` inside `\\?\C:\...`).
        let bytes = s.as_bytes();
        let start_scan = if is_unc_or_device_path(s) {
            if bytes.len() >= 7
                && (bytes[2] == b'?' || bytes[2] == b'.')
                && (bytes[3] == b'\\' || bytes[3] == b'/')
                && bytes[4].is_ascii_alphabetic()
                && bytes[5] == b':'
                && (bytes[6] == b'\\' || bytes[6] == b'/')
            {
                7
            } else {
                3
            }
        } else {
            3
        };
        for i in start_scan..bytes.len().saturating_sub(2) {
            if bytes[i].is_ascii_alphabetic()
                && bytes[i + 1] == b':'
                && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
            {
                return false;
            }
            if bytes[i].is_ascii_whitespace()
                && i + 3 < bytes.len()
                && ((bytes[i + 1] == b'\\' && bytes[i + 2] == b'\\')
                    || (bytes[i + 1] == b'/' && bytes[i + 2] == b'/'))
            {
                return false;
            }
        }
        true
    };

    let mut out = Vec::new();
    // Phase 1: Locate quoted spans that represent a single standalone path target (Windows drive,
    // UNC/device, or `..` traversal — preserving internal consecutive spaces) and record their
    // byte ranges so Phase 2 doesn't split them.
    let mut consumed_ranges: Vec<(usize, usize)> = Vec::new();
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let quote = b;
            let is_escaped_open = quote == b'"' && i > 0 && bytes[i - 1] == b'\\';
            if let Some(rel_end) = bytes[i + 1..].iter().position(|&c| c == quote) {
                let end_idx = i + 1 + rel_end;
                let mut inner = &trimmed[i + 1..end_idx];
                if is_escaped_open && inner.ends_with('\\') && !inner.ends_with(r"\\") {
                    inner = &inner[..inner.len() - 1];
                }
                if looks_like_single_quoted_path(inner) {
                    let s = inner.to_string();
                    if !out.contains(&s) {
                        out.push(s);
                    }
                    consumed_ranges.push((i, end_idx + 1));
                    i = end_idx + 1;
                    continue;
                }
                // Not a standalone path (e.g. a quoted subcommand like `"Remove-Item E:\Secret\a.txt"`
                // or `"type 'E:\My  Docs\a.txt' && del D:\Secret\b.txt"`): do NOT skip its interior!
            }
        }
        i += 1;
    }

    // Phase 2: Replace only the already-extracted standalone quoted path spans with spaces,
    // leaving ALL other text (including quoted subcommands) intact for token/path scanning.
    let mut remainder = String::with_capacity(trimmed.len());
    let mut cursor = 0usize;
    for (start, end) in consumed_ranges {
        if start > cursor {
            remainder.push_str(&trimmed[cursor..start]);
        }
        remainder.push(' ');
        cursor = end;
    }
    if cursor < trimmed.len() {
        remainder.push_str(&trimmed[cursor..]);
    }

    for raw_tok in remainder.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | ',' | ';' | '，' | '；' | '(' | ')' | '|' | '&' | '<' | '>' | '+'
            )
    }) {
        if raw_tok.is_empty() {
            continue;
        }
        let candidate = if is_path_target(raw_tok) {
            raw_tok
        } else if let Some((_, rhs)) = raw_tok.split_once('=') {
            if is_path_target(rhs) {
                rhs
            } else {
                continue;
            }
        } else {
            continue;
        };
        let clean = candidate.to_string();
        if !out.contains(&clean) {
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
        command_context_verified: false,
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
                exact_command: None,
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
                exact_command: None,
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

    #[tokio::test]
    async fn cross_process_brokers_merge_audit_and_respect_clear() {
        let dir = std::env::temp_dir().join(format!("gb_xproc_{}", Uuid::new_v4().simple()));
        let rules_path = dir.join("rules.json");
        let audit_path = dir.join("audit.json");

        let daemon = PermissionBroker::load_or_init(
            PermissionMode::Project,
            Some(rules_path.clone()),
            Some(audit_path.clone()),
        );
        let cli = PermissionBroker::load_or_init(
            PermissionMode::Project,
            Some(rules_path),
            Some(audit_path),
        );

        let mk = |id: &str| PermissionAuditEntry {
            id: id.to_string(),
            ts: now_unix_ts(),
            session_key: None,
            mode: "project".into(),
            decision: "allow".into(),
            kind: "run_command".into(),
            title: "cmd".into(),
            summary: id.to_string(),
            targets: Vec::new(),
            click_method: "simulated".into(),
            decision_source: "manual".into(),
            reason: "ok".into(),
            matched_rule_id: None,
            matched_rule_name: None,
            duration_ms: Some(1),
        };

        daemon.record_audit(mk("daemon_1")).await;
        cli.record_audit(mk("cli_1")).await;
        daemon.record_audit(mk("daemon_2")).await;

        let daemon_ids: Vec<String> = daemon.list_audit_sync().into_iter().map(|e| e.id).collect();
        assert!(daemon_ids.contains(&"daemon_1".to_string()));
        assert!(daemon_ids.contains(&"cli_1".to_string()));
        assert!(daemon_ids.contains(&"daemon_2".to_string()));

        // Clear from daemon, then cli writes a new entry: cleared entries must NOT resurrect!
        daemon.clear_audit().await.unwrap();
        assert!(daemon.list_audit_sync().is_empty());

        cli.record_audit(mk("cli_after_clear")).await;
        let synced_ids: Vec<String> = daemon.list_audit_sync().into_iter().map(|e| e.id).collect();
        assert_eq!(synced_ids, vec!["cli_after_clear".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn disk_write_failure_leaves_live_rules_and_audit_untouched() {
        let dir = std::env::temp_dir().join(format!("gb_diskfail_{}", Uuid::new_v4().simple()));
        let bad_rules_dir = dir.join("rules_is_dir");
        let bad_audit_dir = dir.join("audit_is_dir");
        fs::create_dir_all(&bad_rules_dir).unwrap();
        fs::create_dir_all(&bad_audit_dir).unwrap();

        let broker = PermissionBroker::load_or_init(
            PermissionMode::Project,
            Some(bad_rules_dir),
            Some(bad_audit_dir),
        );

        let err = broker
            .create_rule(PermissionRuleInput {
                id: None,
                name: Some("should fail".into()),
                enabled: Some(true),
                priority: Some(10),
                kind: Some("connect_folders".into()),
                path_prefix: Some("E:\\ValidDir".into()),
                command_pattern: None,
                exact_command: None,
                action: "allow".into(),
                reason: None,
            })
            .await
            .unwrap_err();
        assert!(err.contains("目录"), "expected directory write failure, got: {err}");
        assert!(
            broker.list_rules_sync().is_empty(),
            "failed disk write must NEVER publish rule into live memory"
        );

        // Record an entry in memory (disk write warns) then clear_audit MUST fail and preserve memory
        broker
            .record_audit(PermissionAuditEntry {
                id: "keep_me".into(),
                ts: now_unix_ts(),
                session_key: None,
                mode: "project".into(),
                decision: "allow".into(),
                kind: "run_command".into(),
                title: "t".into(),
                summary: "s".into(),
                targets: Vec::new(),
                click_method: "simulated".into(),
                decision_source: "manual".into(),
                reason: "r".into(),
                matched_rule_id: None,
                matched_rule_name: None,
                duration_ms: Some(1),
            })
            .await;
        assert!(broker.clear_audit().await.is_err());
        assert_eq!(broker.list_audit_sync().len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ask_rule_metadata_preserved_and_timeout_block_records_blocked_decision() {
        let broker = Arc::new(PermissionBroker::new_in_memory(PermissionMode::Project));
        let ask_rule = broker
            .create_rule(PermissionRuleInput {
                id: Some("ask_deploy_rule".into()),
                name: Some("高危部署强制询问".into()),
                enabled: Some(true),
                priority: Some(1),
                kind: Some("run_command".into()),
                path_prefix: None,
                command_pattern: Some("deploy".into()),
                exact_command: None,
                action: "ask".into(),
                reason: Some("必须人工确认".into()),
            })
            .await
            .unwrap();

        // 1) Manual allow preserves ask_rule metadata
        let p1 = build_permission_prompt(
            0,
            None,
            "t",
            "命令执行".into(),
            "deploy prod".into(),
            "允许".into(),
            "跳过".into(),
        );
        let p1_id = p1.id.clone();
        let b1 = Arc::clone(&broker);
        let h1 = tokio::spawn(async move {
            b1.resolve_detailed(
                PermissionMode::Project,
                p1,
                Instant::now() + Duration::from_secs(5),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(broker
            .submit_projected_decision_with_reason(&p1_id, PermissionDecision::Allow, Some("ok".into()))
            .await
            .is_some());
        let res1 = h1.await.unwrap().unwrap();
        assert_eq!(res1.matched_rule_id.as_deref(), Some(ask_rule.id.as_str()));
        assert_eq!(res1.matched_rule_name.as_deref(), Some("高危部署强制询问"));

        // 2) TimeoutAction::Block records decision="blocked" (NOT "skip") + ask_rule metadata
        broker
            .set_project_config(Some(5), Some(TimeoutAction::Block))
            .unwrap();
        let p2 = build_permission_prompt(
            1,
            None,
            "t",
            "命令执行".into(),
            "deploy staging".into(),
            "允许".into(),
            "跳过".into(),
        );
        let err = broker
            .resolve_detailed(
                PermissionMode::Project,
                p2,
                Instant::now() + Duration::from_millis(60),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, BridgeError::Blocked { .. }));
        let audits = broker.list_audit_sync();
        assert_eq!(audits[0].decision, "blocked");
        assert_eq!(audits[0].decision_source, "timeout");
        assert_eq!(audits[0].matched_rule_id.as_deref(), Some(ask_rule.id.as_str()));
        assert_eq!(broker.auto_skipped_total.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn subscribe_with_snapshot_and_concurrent_emit_are_strictly_ordered() {
        let broker = Arc::new(PermissionBroker::new_in_memory(PermissionMode::Project));
        let (start_seq, _snap, mut rx) = broker.subscribe_with_snapshot();
        assert_eq!(start_seq, 0);

        let mut handles = Vec::new();
        for i in 0..32u64 {
            let b = Arc::clone(&broker);
            handles.push(tokio::spawn(async move {
                b.emit_event("permission_mode_changed", json!({ "idx": i }));
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        let mut prev = 0u64;
        for _ in 0..32 {
            let ev = rx.try_recv().expect("all 32 events must arrive in order");
            assert_eq!(ev.seq, prev + 1, "event seq must be strictly consecutive");
            prev = ev.seq;
        }
    }

    #[tokio::test]
    async fn exact_command_rule_blocks_appended_subcommands_and_context_widening() {
        let broker = PermissionBroker::new_in_memory(PermissionMode::Project);
        let rule = broker
            .create_rule(PermissionRuleInput {
                id: None,
                name: Some("精确命令放行".into()),
                enabled: Some(true),
                priority: Some(10),
                kind: Some("run_command".into()),
                path_prefix: Some("E:\\WorkDir".into()),
                command_pattern: Some("git status --short E:\\WorkDir".into()),
                exact_command: Some(true),
                action: "allow".into(),
                reason: Some("仅放行原命令".into()),
            })
            .await
            .unwrap();
        assert!(rule.exact_command);

        // Verified context with verbatim identical command matches
        let mut exact_same = build_permission_prompt(
            1,
            None,
            "t",
            "命令执行".into(),
            "git status --short E:\\WorkDir".into(),
            "允许".into(),
            "跳过".into(),
        );
        exact_same.command_context_verified = true;
        assert!(rule_matches_prompt(&rule, &exact_same));

        // Real unverified Web DOM innerText command card must NEVER auto-allow via exact_command rule
        let unverified_web = build_permission_prompt(
            10,
            None,
            "t",
            "命令执行".into(),
            "git status --short E:\\WorkDir".into(),
            "允许".into(),
            "跳过".into(),
        );
        assert!(!unverified_web.command_context_verified);
        assert!(
            !rule_matches_prompt(&rule, &unverified_web),
            "unverified Web DOM innerText command prompt must fall back to manual approval"
        );

        // Meaningful consecutive whitespace differences must NOT collapse into the same rule!
        let mut extra_spaces = build_permission_prompt(
            11,
            None,
            "t",
            "命令执行".into(),
            "git  status --short E:\\WorkDir".into(),
            "允许".into(),
            "跳过".into(),
        );
        extra_spaces.command_context_verified = true;
        assert!(
            !rule_matches_prompt(&rule, &extra_spaces),
            "consecutive spaces must NOT be collapsed during exact command matching"
        );

        // Quoted filenames with consecutive spaces must remain distinct
        let quoted_rule = broker
            .create_rule(PermissionRuleInput {
                id: None,
                name: Some("带空格文件名命令".into()),
                enabled: Some(true),
                priority: Some(10),
                kind: Some("run_command".into()),
                path_prefix: Some("E:\\WorkDir".into()),
                command_pattern: Some("rm \"E:\\WorkDir\\a  b.txt\"".into()),
                exact_command: Some(true),
                action: "allow".into(),
                reason: None,
            })
            .await
            .unwrap();
        let mut quoted_same = build_permission_prompt(
            12,
            None,
            "t",
            "命令执行".into(),
            "rm \"E:\\WorkDir\\a  b.txt\"".into(),
            "允许".into(),
            "跳过".into(),
        );
        quoted_same.command_context_verified = true;
        assert!(rule_matches_prompt(&quoted_rule, &quoted_same));
        let mut quoted_diff_space = build_permission_prompt(
            13,
            None,
            "t",
            "命令执行".into(),
            "rm \"E:\\WorkDir\\a b.txt\"".into(),
            "允许".into(),
            "跳过".into(),
        );
        quoted_diff_space.command_context_verified = true;
        assert!(
            !rule_matches_prompt(&quoted_rule, &quoted_diff_space),
            "different spacing inside quoted path must NOT match"
        );

        // Control characters in raw command must be rejected BEFORE any trimming/normalizing
        assert!(
            validate_exact_command_text("git status\t--short").is_err(),
            "tab control char must be rejected"
        );
        assert!(
            validate_exact_command_text("git status\nrm -rf /").is_err(),
            "newline control char must be rejected"
        );

        let mut appended = build_permission_prompt(
            2,
            None,
            "t",
            "命令执行".into(),
            "git status --short E:\\WorkDir && rm -rf E:\\WorkDir".into(),
            "允许".into(),
            "跳过".into(),
        );
        appended.command_context_verified = true;
        assert!(
            !rule_matches_prompt(&rule, &appended),
            "exact_command rule must NEVER match a command with appended operations"
        );

        let mut extra_flag = build_permission_prompt(
            3,
            None,
            "t",
            "命令执行".into(),
            "git status --short E:\\WorkDir --ignored".into(),
            "允许".into(),
            "跳过".into(),
        );
        extra_flag.command_context_verified = true;
        assert!(!rule_matches_prompt(&rule, &extra_flag));

        // Exact rule without path_prefix must not auto-allow a prompt that introduces directory targets
        let no_dir_rule = broker
            .create_rule(PermissionRuleInput {
                id: None,
                name: Some("无目录精确命令".into()),
                enabled: Some(true),
                priority: Some(10),
                kind: Some("run_command".into()),
                path_prefix: None,
                command_pattern: Some("cargo --version".into()),
                exact_command: Some(true),
                action: "allow".into(),
                reason: None,
            })
            .await
            .unwrap();
        let mut with_target = build_permission_prompt(
            4,
            None,
            "t",
            "命令执行".into(),
            "cargo --version".into(),
            "允许".into(),
            "跳过".into(),
        );
        with_target.command_context_verified = true;
        with_target.targets.push("E:\\OtherDir".into());
        assert!(
            !rule_matches_prompt(&no_dir_rule, &with_target),
            "exact allow rule without path_prefix must not match prompt with explicit directory targets"
        );
    }

    #[tokio::test]
    async fn concurrent_clear_and_query_never_resurrects_stale_audit() {
        let dir = std::env::temp_dir().join(format!("gb_clear_race_{}", Uuid::new_v4().simple()));
        let rules_path = dir.join("rules.json");
        let audit_path = dir.join("audit.json");

        let daemon = Arc::new(PermissionBroker::load_or_init(
            PermissionMode::Project,
            Some(rules_path.clone()),
            Some(audit_path.clone()),
        ));
        let cli = PermissionBroker::load_or_init(
            PermissionMode::Project,
            Some(rules_path),
            Some(audit_path),
        );

        let mk = |id: &str| PermissionAuditEntry {
            id: id.to_string(),
            ts: now_unix_ts(),
            session_key: None,
            mode: "project".into(),
            decision: "allow".into(),
            kind: "run_command".into(),
            title: "cmd".into(),
            summary: id.to_string(),
            targets: Vec::new(),
            click_method: "simulated".into(),
            decision_source: "manual".into(),
            reason: "ok".into(),
            matched_rule_id: None,
            matched_rule_name: None,
            duration_ms: Some(1),
        };

        for round in 0..12u32 {
            cli.record_audit(mk(&format!("cli_old_{round}"))).await;
            let d_query = Arc::clone(&daemon);
            let d_clear = Arc::clone(&daemon);
            let qh = tokio::task::spawn_blocking(move || {
                for _ in 0..8 {
                    let _ = d_query.list_audit_sync();
                }
            });
            let ch = tokio::spawn(async move {
                d_clear.clear_audit().await.unwrap();
            });
            let (qr, cr) = tokio::join!(qh, ch);
            qr.unwrap();
            cr.unwrap();
            assert!(
                daemon.list_audit_sync().is_empty(),
                "cleared audit must never resurrect after round {round}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn audit_write_recovery_flushes_entries_from_temporary_disk_failure() {
        let dir = std::env::temp_dir().join(format!("gb_recover_{}", Uuid::new_v4().simple()));
        let rules_path = dir.join("rules.json");
        let audit_path = dir.join("audit.json");

        let broker = PermissionBroker::load_or_init(
            PermissionMode::Project,
            Some(rules_path.clone()),
            Some(audit_path.clone()),
        );

        let mk = |id: &str| PermissionAuditEntry {
            id: id.to_string(),
            ts: now_unix_ts(),
            session_key: None,
            mode: "project".into(),
            decision: "allow".into(),
            kind: "run_command".into(),
            title: "cmd".into(),
            summary: id.to_string(),
            targets: Vec::new(),
            click_method: "simulated".into(),
            decision_source: "manual".into(),
            reason: "ok".into(),
            matched_rule_id: None,
            matched_rule_name: None,
            duration_ms: Some(1),
        };

        // 1) Initial persisted entry on disk
        broker.record_audit(mk("disk_initial")).await;
        assert_eq!(broker.list_audit_sync().len(), 1);

        // 2) Simulate temporary disk write failure by marking the existing audit file read-only
        let mut perms = fs::metadata(&audit_path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&audit_path, perms).unwrap();

        broker.record_audit(mk("during_failure")).await;
        let ids_during: Vec<String> = broker.list_audit_sync().into_iter().map(|e| e.id).collect();
        assert!(ids_during.contains(&"during_failure".to_string()));
        assert!(ids_during.contains(&"disk_initial".to_string()));

        // 3) Restore writability and write next entry -> BOTH during_failure and after_recovery MUST persist!
        let mut perms = fs::metadata(&audit_path).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&audit_path, perms).unwrap();

        broker.record_audit(mk("after_recovery")).await;
        let ids_after: Vec<String> = broker.list_audit_sync().into_iter().map(|e| e.id).collect();
        assert_eq!(
            ids_after,
            vec![
                "after_recovery".to_string(),
                "during_failure".to_string(),
                "disk_initial".to_string(),
            ]
        );

        // Reload fresh broker from disk to confirm all 3 entries actually landed on disk
        let reloaded = PermissionBroker::load_or_init(
            PermissionMode::Project,
            Some(rules_path),
            Some(audit_path.clone()),
        );
        let reloaded_ids: Vec<String> = reloaded.list_audit_sync().into_iter().map(|e| e.id).collect();
        assert_eq!(reloaded_ids, ids_after);

        // Clear semantics preserved after recovery
        broker.clear_audit().await.unwrap();
        broker.record_audit(mk("post_clear")).await;
        let post_ids: Vec<String> = reloaded.list_audit_sync().into_iter().map(|e| e.id).collect();
        assert_eq!(post_ids, vec!["post_clear".to_string()]);

        // Cross-process clear guard (RV447 P2): if another process clears disk to `[]` AFTER
        // a local write failed, subsequent recovery write must NOT resurrect the pre-clear entry.
        let mut perms = fs::metadata(&audit_path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&audit_path, perms).unwrap();
        broker.record_audit(mk("pre_xproc_clear_fail")).await;

        let mut perms = fs::metadata(&audit_path).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&audit_path, perms).unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        reloaded.clear_audit().await.unwrap();

        broker.record_audit(mk("after_xproc_clear")).await;
        let final_ids: Vec<String> = reloaded.list_audit_sync().into_iter().map(|e| e.id).collect();
        assert_eq!(
            final_ids,
            vec!["after_xproc_clear".to_string()],
            "entry that failed before cross-process clear must NOT resurrect on recovery"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rv452_command_classification_and_subcommand_path_extraction_are_safe() {
        // 1) Command title mentioning "文件夹/目录/folder" in summary MUST remain RunCommand, never ConnectFolders
        assert_eq!(
            classify_permission_kind("命令执行", "del E:\\目录\\folder\\a.txt"),
            PermissionKind::RunCommand
        );
        assert_eq!(
            classify_permission_kind("Run command", "rm -rf E:\\SafeFolder\\directory\\x"),
            PermissionKind::RunCommand
        );
        // Generic/empty title with path containing "Folder"/"目录" MUST NOT become ConnectFolders
        assert_eq!(
            classify_permission_kind("允许操作", "rm -rf E:\\SafeFolder\\测试目录\\x"),
            PermissionKind::Unknown
        );
        assert_eq!(
            classify_permission_kind("运行操作", "del E:\\SafeFolder\\a.txt"),
            PermissionKind::RunCommand
        );
        // Ambiguous folder title with command signal in summary must NOT become ConnectFolders
        assert_eq!(
            classify_permission_kind("关联文件夹", "执行 powershell 脚本清理 E:\\SafeDir"),
            PermissionKind::Unknown
        );
        // Pure folder grant remains ConnectFolders
        assert_eq!(
            classify_permission_kind("关联文件夹", "允许访问以下文件夹： • E:\\SafeDir"),
            PermissionKind::ConnectFolders
        );

        // 2) Quoted subcommands MUST NOT lose embedded drive-letter paths while preserving quoted space paths
        assert_eq!(
            parse_targets_from_summary(r#"powershell -Command "Remove-Item E:\Secret\a.txt""#),
            vec!["E:\\Secret\\a.txt".to_string()]
        );
        assert_eq!(
            parse_targets_from_summary(r#"cmd /c "copy E:\Safe\a.txt D:\Secret\b.txt""#),
            vec!["E:\\Safe\\a.txt".to_string(), "D:\\Secret\\b.txt".to_string()]
        );
        assert_eq!(
            parse_targets_from_summary(r#"cmd /c "type 'E:\My  Docs\a.txt' && del D:\Secret\b.txt""#),
            vec!["E:\\My  Docs\\a.txt".to_string(), "D:\\Secret\\b.txt".to_string()]
        );
        assert_eq!(
            parse_targets_from_summary(r#"rm "E:\CmdDir\a  b.txt""#),
            vec!["E:\\CmdDir\\a  b.txt".to_string()]
        );
        assert_eq!(
            parse_targets_from_summary(r#"cargo test --manifest-path=E:\Work\Cargo.toml"#),
            vec!["E:\\Work\\Cargo.toml".to_string()]
        );

        // 3) Directory allow rule on E:\Safe must reject quoted subcommand touching D:\Secret,
        //    and directory skip rule on D:\Secret MUST catch it!
        let broker = PermissionBroker::new_in_memory(PermissionMode::Project);
        let allow_safe = broker
            .create_rule(PermissionRuleInput {
                id: None,
                name: Some("允许安全目录".into()),
                enabled: Some(true),
                priority: Some(20),
                kind: None,
                path_prefix: Some("E:\\Safe".into()),
                command_pattern: None,
                exact_command: None,
                action: "allow".into(),
                reason: None,
            })
            .await
            .unwrap();
        let skip_secret = broker
            .create_rule(PermissionRuleInput {
                id: None,
                name: Some("拦截机密目录".into()),
                enabled: Some(true),
                priority: Some(10),
                kind: None,
                path_prefix: Some("D:\\Secret".into()),
                command_pattern: None,
                exact_command: None,
                action: "skip".into(),
                reason: None,
            })
            .await
            .unwrap();

        let mut p_subcmd = build_permission_prompt(
            1,
            None,
            "t",
            "命令执行".into(),
            r#"cmd /c "copy E:\Safe\a.txt D:\Secret\b.txt""#.into(),
            "允许".into(),
            "跳过".into(),
        );
        p_subcmd.command_context_verified = true;
        assert!(
            !rule_matches_prompt(&allow_safe, &p_subcmd),
            "E:\\Safe allow rule must reject subcommand also touching D:\\Secret"
        );
        assert!(
            rule_matches_prompt(&skip_secret, &p_subcmd),
            "D:\\Secret skip rule must catch path inside quoted subcommand"
        );

        // 4) Unverified Web DOM card carrying command signals must NEVER auto-allow via dir-only rule
        let p_web_ambig = build_permission_prompt(
            2,
            None,
            "t",
            "关联文件夹".into(),
            "执行 powershell 命令操作 • E:\\Safe".into(),
            "允许".into(),
            "跳过".into(),
        );
        assert!(!p_web_ambig.command_context_verified);
        assert!(
            !rule_matches_prompt(&allow_safe, &p_web_ambig),
            "unverified Web DOM card with command signal must never auto-allow via dir-only rule"
        );

        // 5) TT200 AC3: UNC, Windows device paths, and relative `..` traversals alongside safe paths
        //    must be extracted into targets and rejected by directory allow rules!
        for dangerous in [
            r"允许访问以下文件夹： E:\Safe\a \\evil-server\share\secret",
            r"允许访问以下文件夹： E:\Safe\a //evil-server/share/secret",
            r"允许访问以下文件夹： E:\Safe\a \\?\C:\Windows\System32",
            r"允许访问以下文件夹： E:\Safe\a ..\..\Secret",
            r#"cmd /c "type \"E:\Safe\a.txt\" && type \"\\evil-server\share\key.txt\"""#,
            r#"powershell -Command "Get-Content 'E:\Safe\a.txt'; Get-Content '\\.\PhysicalDrive0'""#,
            r#"powershell -Command "Get-Content 'E:\Safe\a.txt'; Get-Content '\\?\C:\Windows\System32\drivers\etc\hosts'""#,
            r#"cmd /c "cd /d E:\Safe && type ..\..\Windows\win.ini""#,
            r#"bash -c "cd E:/Safe && cat ../../etc/passwd""#,
        ] {
            let mut p = build_permission_prompt(
                3,
                None,
                "t",
                "命令执行".into(),
                dangerous.into(),
                "允许".into(),
                "跳过".into(),
            );
            p.command_context_verified = true;
            assert!(
                p.targets.len() >= 2,
                "must extract dangerous target alongside safe path for {dangerous:?}, got {:?}",
                p.targets
            );
            assert!(
                !rule_matches_prompt(&allow_safe, &p),
                "allow_safe must NEVER auto-allow dangerous path vector: {dangerous:?} (targets={:?})",
                p.targets
            );
        }

        // 6) RV454 R5 regression fix: ordinary folder names containing words like `Network`,
        //    `shell`, `command`, or `脚本` in a real Web folder grant card MUST stay ConnectFolders
        //    and match folder allow/skip/ask rules normally, while disguised commands still stay Unknown!
        let allow_network = broker
            .create_rule(PermissionRuleInput {
                id: None,
                name: Some("允许 Network 目录".into()),
                enabled: Some(true),
                priority: Some(5),
                kind: Some("connect_folders".into()),
                path_prefix: Some("E:\\Project\\Network".into()),
                command_pattern: None,
                exact_command: None,
                action: "allow".into(),
                reason: None,
            })
            .await
            .unwrap();

        for folder_path in [
            r"E:\Project\Network",
            r"E:\Project\Network\shell_tools",
            r"E:\Project\Network\脚本仓库",
        ] {
            let summary = format!("允许访问以下文件夹： • {folder_path}");
            let p_real_folder = build_permission_prompt(
                4,
                None,
                "t",
                "关联文件夹".into(),
                summary,
                "允许".into(),
                "跳过".into(),
            );
            assert!(!p_real_folder.command_context_verified);
            assert_eq!(
                p_real_folder.kind,
                PermissionKind::ConnectFolders,
                "real folder grant for {folder_path} must remain ConnectFolders"
            );
            assert!(
                rule_matches_prompt(&allow_network, &p_real_folder),
                "folder allow rule must match real Web folder grant for {folder_path}"
            );
        }

        // Disguised command stuffed into a bullet item MUST still be classified Unknown and blocked
        let p_disguised_bullet = build_permission_prompt(
            5,
            None,
            "t",
            "关联文件夹".into(),
            r"允许访问以下文件夹： • powershell -c del E:\Project\Network".into(),
            "允许".into(),
            "跳过".into(),
        );
        assert_eq!(p_disguised_bullet.kind, PermissionKind::Unknown);
        assert!(!rule_matches_prompt(&allow_network, &p_disguised_bullet));
    }
}
