use serde::Serialize;
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, warn};
use uuid::Uuid;

/// Default Magpie HUD / Flow Coding usage ledger path:
/// `%USERPROFILE%\.config\magpie\usage.jsonl` (or `$HOME/.config/magpie/usage.jsonl`).
pub fn default_magpie_usage_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("GEMINI_BRIDGE_MAGPIE_USAGE_PATH") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join(".config").join("magpie").join("usage.jsonl")
}

/// Format a `SystemTime` as RFC3339 UTC with millisecond precision (`YYYY-MM-DDTHH:MM:SS.mmmZ`),
/// directly accepted by `chrono::DateTime::parse_from_rfc3339` in `magpie-hud-core`.
pub fn format_rfc3339_utc(time: SystemTime) -> String {
    let dur = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

pub fn now_rfc3339_utc() -> String {
    format_rfc3339_utc(SystemTime::now())
}

/// Howard Hinnant's civil_from_days algorithm (days since 1970-01-01 -> (year, month, day)).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

/// Estimate token count for mixed CJK + Latin/code text.
/// CJK characters average ~1.4 chars/token; ASCII/Latin averages ~4.0 chars/token.
pub fn estimate_tokens(text: &str) -> u64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let mut cjk_chars: u64 = 0;
    let mut other_chars: u64 = 0;
    for ch in trimmed.chars() {
        if is_cjk_or_wide(ch) {
            cjk_chars += 1;
        } else {
            other_chars += 1;
        }
    }
    // cjk * 0.72 + other * 0.26 (ceil, minimum 1 for non-empty text)
    let cjk_tokens = (cjk_chars * 72 + 99) / 100;
    let other_tokens = (other_chars * 26 + 99) / 100;
    (cjk_tokens + other_tokens).max(1)
}

fn is_cjk_or_wide(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
    )
}

#[derive(Debug, Clone)]
pub struct MagpieUsageRecord {
    pub session: String,
    pub native_session: Option<String>,
    pub response_id: Option<String>,
    pub harness: String,
    pub provider_account: String,
    pub requested_model: String,
    pub served_model: String,
    pub effort: Option<String>,
    pub status: u16,
    pub error: Option<String>,
    pub tries: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub duration_ms: u64,
    pub ttft_ms: Option<u64>,
    pub stop_reason: String,
    pub user_agent: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MagpieUsageStatus {
    pub enabled: bool,
    pub path: String,
    pub records_written: u64,
    pub last_error: Option<String>,
}

/// Thread-safe JSONL appender compatible with `magpie-hud-core::usage::RawUsageLine`
/// and Flow Coding's `flow-agent-ops::usage::MagpieTail` + `agent_model_feedback::resolve_route`.
pub struct MagpieUsageWriter {
    enabled: bool,
    path: PathBuf,
    write_lock: Mutex<()>,
    records_written: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl MagpieUsageWriter {
    pub fn new(enabled: bool, override_path: Option<PathBuf>) -> Self {
        let path = override_path.unwrap_or_else(default_magpie_usage_path);
        Self {
            enabled,
            path,
            write_lock: Mutex::new(()),
            records_written: AtomicU64::new(0),
            last_error: Mutex::new(None),
        }
    }

    pub fn status(&self) -> MagpieUsageStatus {
        MagpieUsageStatus {
            enabled: self.enabled,
            path: self.path.to_string_lossy().to_string(),
            records_written: self.records_written.load(Ordering::Relaxed),
            last_error: self.last_error.lock().ok().and_then(|g| g.clone()),
        }
    }

    /// Format a `MagpieUsageRecord` into a single JSON object matching Magpie HUD & Flow Coding schema.
    pub fn build_json_value(rec: &MagpieUsageRecord) -> Value {
        let rid = format!("gb_{}", Uuid::new_v4().simple());
        let trimmed_session = rec.session.trim();
        let session = if trimmed_session.is_empty() {
            format!("gb-{}", &rid[3..15])
        } else {
            trimmed_session.to_string()
        };
        let native_session = rec
            .native_session
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or((!trimmed_session.is_empty()).then_some(trimmed_session));
        let harness = if rec.harness.trim().is_empty() {
            "gemini-bridge".to_string()
        } else {
            rec.harness.trim().to_string()
        };
        let account = if rec.provider_account.trim().is_empty() {
            "gemini-web-u0".to_string()
        } else {
            rec.provider_account.trim().to_string()
        };

        let mut map = Map::new();
        map.insert("t".into(), Value::String(now_rfc3339_utc()));
        map.insert("rid".into(), Value::String(rid));
        map.insert("session".into(), Value::String(session));
        if let Some(ns) = native_session {
            map.insert("native_session".into(), Value::String(ns.to_string()));
        }
        if let Some(resp_id) = rec
            .response_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            map.insert("response_id".into(), Value::String(resp_id.to_string()));
        }
        map.insert("harness".into(), Value::String(harness.clone()));
        map.insert("agent".into(), Value::String(harness));
        map.insert("via".into(), Value::String("gemini-bridge".into()));
        map.insert("callerKeyId".into(), Value::String("gemini-bridge".into()));
        map.insert(
            "callerKeyName".into(),
            Value::String("Gemini Bridge".into()),
        );
        map.insert("provider".into(), Value::String("gemini-bridge".into()));
        map.insert("providerAccount".into(), Value::String(account));
        map.insert("req".into(), Value::String(rec.requested_model.clone()));
        map.insert("model".into(), Value::String(rec.served_model.clone()));
        map.insert("served".into(), Value::String(rec.served_model.clone()));

        if let Some(eff) = rec
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        {
            map.insert("effort".into(), Value::String(eff.to_ascii_lowercase()));
        }

        map.insert("status".into(), json!(rec.status));
        map.insert("tries".into(), json!(rec.tries.max(1)));
        map.insert("in".into(), json!(rec.input_tokens));
        map.insert("out".into(), json!(rec.output_tokens));
        map.insert("cache_read".into(), json!(0));
        map.insert("cache_unknown".into(), Value::Bool(true));
        map.insert("ms".into(), json!(rec.duration_ms));

        if let Some(ttft) = rec.ttft_ms {
            let clamped = if rec.duration_ms > 0 {
                ttft.min(rec.duration_ms)
            } else {
                ttft
            };
            map.insert("ttft_ms".into(), json!(clamped));
            map.insert("ttft_exact".into(), Value::Bool(true));
        }

        if !rec.stop_reason.is_empty() {
            map.insert("stop".into(), Value::String(rec.stop_reason.clone()));
        }
        if let Some(err) = rec.error.as_deref().filter(|s| !s.trim().is_empty()) {
            map.insert("err".into(), Value::String(err.to_string()));
        }
        if let Some(ua) = rec.user_agent.as_deref().filter(|s| !s.trim().is_empty()) {
            map.insert("userAgent".into(), Value::String(ua.to_string()));
        }

        Value::Object(map)
    }

    /// Append one JSONL record atomically to `usage.jsonl`. Errors are logged and recorded
    /// in `last_error` without interrupting gateway responses.
    pub fn record(&self, rec: &MagpieUsageRecord) {
        if !self.enabled {
            return;
        }
        let val = Self::build_json_value(rec);
        let Ok(mut line) = serde_json::to_string(&val) else {
            return;
        };
        line.push('\n');

        let _guard = match self.write_lock.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };

        if let Some(parent) = self.path.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                let msg = format!("create_dir_all({}) failed: {e}", parent.display());
                warn!("Magpie usage ledger write skipped: {msg}");
                if let Ok(mut err_g) = self.last_error.lock() {
                    *err_g = Some(msg);
                }
                return;
            }
        }

        match OpenOptions::new().create(true).append(true).open(&self.path) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(line.as_bytes()) {
                    let msg = format!("write failed: {e}");
                    warn!("Magpie usage ledger append failed: {msg}");
                    if let Ok(mut err_g) = self.last_error.lock() {
                        *err_g = Some(msg);
                    }
                } else {
                    self.records_written.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut err_g) = self.last_error.lock() {
                        *err_g = None;
                    }
                    debug!(
                        "Appended Magpie HUD usage record (account={}, model={}, in={}, out={}, ms={}) -> {}",
                        rec.provider_account,
                        rec.served_model,
                        rec.input_tokens,
                        rec.output_tokens,
                        rec.duration_ms,
                        self.path.display()
                    );
                }
            }
            Err(e) => {
                let msg = format!("open({}) failed: {e}", self.path.display());
                warn!("Magpie usage ledger open failed: {msg}");
                if let Ok(mut err_g) = self.last_error.lock() {
                    *err_g = Some(msg);
                }
            }
        }
    }
}

/// Infer a clean Magpie HUD `harness` identifier from incoming HTTP headers.
pub fn infer_harness_from_headers(headers: &axum::http::HeaderMap) -> (String, Option<String>) {
    let explicit = headers
        .get("x-harness")
        .or_else(|| headers.get("x-client-name"))
        .or_else(|| headers.get("x-originator"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(h) = explicit {
        return (h, ua);
    }

    if let Some(ref ua_str) = ua {
        let low = ua_str.to_ascii_lowercase();
        if low.contains("claude") {
            return ("claude-code".to_string(), ua);
        }
        if low.contains("codex") {
            return ("codex".to_string(), ua);
        }
        if low.contains("flow-coding") || low.contains("flow_coding") {
            return ("flow-coding".to_string(), ua);
        }
        if low.contains("cursor") {
            return ("Cursor".to_string(), ua);
        }
        if low.contains("pi-coding-agent") || low.contains("pi-ai") {
            return ("pi".to_string(), ua);
        }
    }

    if headers.contains_key("x-session-affinity") || headers.contains_key("x-session-id") {
        if ua
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains("openai/js"))
        {
            return ("pi".to_string(), ua);
        }
    }

    ("gemini-bridge".to_string(), ua)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn rfc3339_epoch_and_known_date() {
        assert_eq!(format_rfc3339_utc(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        // 2026-12-24T08:30:45.123Z -> 1798101045.123s
        let t = UNIX_EPOCH + Duration::from_secs(1_798_101_045) + Duration::from_millis(123);
        assert_eq!(format_rfc3339_utc(t), "2026-12-24T08:30:45.123Z");
    }

    #[test]
    fn token_estimation_handles_ascii_and_cjk() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("   "), 0);
        let en = estimate_tokens("Hello world, this is a simple English sentence for testing.");
        assert!((10..=25).contains(&en), "unexpected en tokens: {en}");
        let zh = estimate_tokens("你好世界，这是一个用于测试中文 token 估算的句子。");
        assert!((12..=30).contains(&zh), "unexpected zh tokens: {zh}");
    }

    #[test]
    fn writes_valid_magpie_hud_jsonl_line() {
        let tmp = std::env::temp_dir().join(format!("gb_magpie_test_{}.jsonl", Uuid::new_v4().simple()));
        let writer = MagpieUsageWriter::new(true, Some(tmp.clone()));
        writer.record(&MagpieUsageRecord {
            session: "sess-abc-123".into(),
            native_session: Some("01a297f2-80d9-76b6-821a-9a85b69d31c6".into()),
            response_id: Some("chatcmpl-3e6007b1d2c2".into()),
            harness: "pi".into(),
            provider_account: "alice@gmail.com".into(),
            requested_model: "gemini-web-auto".into(),
            served_model: "gemini-4-neon".into(),
            effort: Some("high".into()),
            status: 200,
            error: None,
            tries: 2,
            input_tokens: 320,
            output_tokens: 180,
            duration_ms: 4200,
            ttft_ms: Some(850),
            stop_reason: "stop".into(),
            user_agent: Some("OpenAI/JS 4.86.1".into()),
        });

        let content = fs::read_to_string(&tmp).expect("jsonl written");
        let _ = fs::remove_file(&tmp);
        let line = content.lines().next().expect("at least 1 line");
        let parsed: Value = serde_json::from_str(line).expect("valid json");
        assert_eq!(parsed["session"], "sess-abc-123");
        assert_eq!(
            parsed["native_session"],
            "01a297f2-80d9-76b6-821a-9a85b69d31c6"
        );
        assert_eq!(parsed["response_id"], "chatcmpl-3e6007b1d2c2");
        assert_eq!(parsed["providerAccount"], "alice@gmail.com");
        assert_eq!(parsed["provider"], "gemini-bridge");
        assert_eq!(parsed["req"], "gemini-web-auto");
        assert_eq!(parsed["model"], "gemini-4-neon");
        assert_eq!(parsed["served"], "gemini-4-neon");
        assert_eq!(parsed["effort"], "high");
        assert_eq!(parsed["status"], 200);
        assert_eq!(parsed["tries"], 2);
        assert_eq!(parsed["in"], 320);
        assert_eq!(parsed["out"], 180);
        assert_eq!(parsed["ms"], 4200);
        assert_eq!(parsed["ttft_ms"], 850);
        assert_eq!(parsed["ttft_exact"], true);
        assert_eq!(parsed["cache_unknown"], true);
        assert!(parsed["t"].as_str().unwrap().ends_with('Z'));
        assert_eq!(writer.status().records_written, 1);
    }
}
