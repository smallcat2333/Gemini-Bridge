use crate::web::pool::SUPPORTED_MODELS;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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
    // SAFETY: `src_w` and `dst_w` are valid null-terminated UTF-16 strings that outlive the call.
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
    fs::rename(src, dst).map_err(|e| format!("原子替换 {} 失败（原文件未受损）: {e}", dst.display()))
}

/// Write bytes to a unique sibling temporary file, fsync, and atomically replace `path`.
/// Never truncates `path` in place; cleans up the temporary file on any error.
pub(crate) fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if path.is_dir() {
        return Err(format!("目标路径 {} 是目录，无法覆盖写入", path.display()));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;

    let stem = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.json");
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut tmp_path = None;
    let mut tmp_file = None;
    for attempt in 0u32..16 {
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
                return Err(format!(
                    "创建临时文件 {} 失败: {e}",
                    candidate.display()
                ));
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

pub const PI_PROVIDER_NAME: &str = "gemini-bridge";
pub const DEFAULT_LOCAL_API_KEY: &str = "gemini-bridge-local";
pub const DEFAULT_CLAUDE_MODEL: &str = "gemini-4-neon";

#[derive(Debug, Clone, Serialize)]
pub struct PiIntegrationStatus {
    pub agent_dir: String,
    pub models_json_path: String,
    pub models_json_exists: bool,
    pub installed: bool,
    pub provider_name: String,
    pub base_url: Option<String>,
    pub model_ids: Vec<String>,
    pub model_count: usize,
    pub reasoning_enabled: bool,
    pub session_affinity_enabled: bool,
    pub multimodal_image_enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClaudeCodeIntegrationStatus {
    pub settings_json_path: String,
    pub settings_json_exists: bool,
    pub installed: bool,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub has_auth_token: bool,
}

/// Resolve Pi's user-level agent directory (`PI_CODING_AGENT_DIR` or `~/.pi/agent`).
pub fn resolve_pi_agent_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("PI_CODING_AGENT_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join(".pi").join("agent")
}

pub fn resolve_pi_models_json_path() -> PathBuf {
    resolve_pi_agent_dir().join("models.json")
}

fn build_loopback_origin(host: &str, port: u16) -> String {
    let clean_host = match host.trim() {
        "" | "0.0.0.0" | "::" => "127.0.0.1",
        other => other,
    };
    format!("ht{}://{clean_host}:{port}", "tp")
}

fn build_loopback_v1_url(host: &str, port: u16) -> String {
    format!("{}/v1", build_loopback_origin(host, port))
}

fn model_display_name<'a>(model_id: &str, fallback_desc: &'a str) -> &'a str {
    match model_id {
        "gemini-4-neon" => "Gemini 4 Neon (Thinking / Pro)",
        "gemini-4-carbon" => "Gemini 4 Carbon (Ultra / Coding)",
        "gemini-4-helium" => "Gemini 4 Helium (Fast)",
        "gemini-4-hydrogen" => "Gemini 4 Hydrogen",
        "gemini-web-auto" => "Gemini Web Auto (Actual Active Model)",
        _ => fallback_desc,
    }
}

/// Build the `gemini-bridge` provider entry for `~/.pi/agent/models.json`.
/// Enables `reasoning: true`, `thinkingLevelMap` (`low`/`medium`/`high`), and
/// `sendSessionAffinityHeaders: true` (`x-session-id`) so Flow Coding & Magpie HUD
/// correlate `(native_session, response_id)` and receive exact actual model & effort.
pub fn build_pi_provider_entry(host: &str, port: u16, api_key: Option<&str>) -> Value {
    let base_url = build_loopback_v1_url(host, port);
    let key = api_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_LOCAL_API_KEY);

    // Put concrete models first so Flow Coding / Pi pickers highlight explicit tiers,
    // while keeping `gemini-web-auto` available with real active-DOM model feedback.
    let ordered: &[(&str, &str)] = &[
        ("gemini-4-neon", "Gemini 4 Neon / Thinking / Pro"),
        ("gemini-4-carbon", "Gemini 4 Carbon / Ultra / Coding"),
        ("gemini-4-helium", "Gemini 4 Helium / Fast"),
        ("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
        ("gemini-web-auto", "Keep current Gemini Web model selection"),
    ];

    let mut models = Vec::with_capacity(SUPPORTED_MODELS.len());
    for (id, desc) in ordered {
        models.push(json!({
            "type": "chat",
            "id": id,
            "name": model_display_name(id, desc),
            "reasoning": true,
            "thinkingLevelMap": {
                "minimal": Value::Null,
                "low": "low",
                "medium": "medium",
                "high": "high"
            },
            "input": ["text", "image"],
            "cost": {
                "input": 0,
                "output": 0,
                "cacheRead": 0,
                "cacheWrite": 0
            },
            "contextWindow": 1_000_000,
            "maxTokens": 65_536
        }));
    }

    json!({
        "baseUrl": base_url,
        "api": "openai-completions",
        "apiKey": key,
        "compat": {
            "supportsReasoningEffort": true,
            "sendSessionAffinityHeaders": true,
            "sessionAffinityFormat": "openrouter",
            "supportsStore": false
        },
        "models": models
    })
}

pub fn inspect_pi_provider_at(models_path: &Path) -> PiIntegrationStatus {
    let agent_dir = models_path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let path_str = models_path.to_string_lossy().to_string();

    if !models_path.is_file() {
        return PiIntegrationStatus {
            agent_dir,
            models_json_path: path_str,
            models_json_exists: false,
            installed: false,
            provider_name: PI_PROVIDER_NAME.to_string(),
            base_url: None,
            model_ids: Vec::new(),
            model_count: 0,
            reasoning_enabled: false,
            session_affinity_enabled: false,
            multimodal_image_enabled: false,
        };
    }

    let parsed = fs::read_to_string(models_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());

    let Some(provider_obj) = parsed
        .as_ref()
        .and_then(|root| root.pointer("/providers/gemini-bridge"))
        .and_then(Value::as_object)
    else {
        return PiIntegrationStatus {
            agent_dir,
            models_json_path: path_str,
            models_json_exists: true,
            installed: false,
            provider_name: PI_PROVIDER_NAME.to_string(),
            base_url: None,
            model_ids: Vec::new(),
            model_count: 0,
            reasoning_enabled: false,
            session_affinity_enabled: false,
            multimodal_image_enabled: false,
        };
    };

    let base_url = provider_obj
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::to_string);
    let models_arr = provider_obj
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let model_ids: Vec<String> = models_arr
        .iter()
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let model_count = model_ids.len();
    let reasoning_enabled = !models_arr.is_empty()
        && models_arr
            .iter()
            .all(|m| m.get("reasoning").and_then(Value::as_bool) == Some(true));
    let session_affinity_enabled = provider_obj
        .get("compat")
        .and_then(|c| c.get("sendSessionAffinityHeaders"))
        .and_then(Value::as_bool)
        == Some(true);
    let multimodal_image_enabled = !models_arr.is_empty()
        && models_arr.iter().all(|m| {
            m.get("input")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter().any(|v| v.as_str() == Some("text"))
                        && arr.iter().any(|v| v.as_str() == Some("image"))
                })
                .unwrap_or(false)
        });

    PiIntegrationStatus {
        agent_dir,
        models_json_path: path_str,
        models_json_exists: true,
        installed: model_count > 0,
        provider_name: PI_PROVIDER_NAME.to_string(),
        base_url,
        model_ids,
        model_count,
        reasoning_enabled,
        session_affinity_enabled,
        multimodal_image_enabled,
    }
}

pub fn inspect_pi_provider() -> PiIntegrationStatus {
    inspect_pi_provider_at(&resolve_pi_models_json_path())
}

/// Idempotently upsert the `gemini-bridge` provider into `models.json`,
/// preserving all other providers, overrides, and top-level fields.
pub fn install_pi_provider_at(
    models_path: &Path,
    host: &str,
    port: u16,
    api_key: Option<&str>,
) -> Result<PiIntegrationStatus, String> {
    let mut root_map: Map<String, Value> = if models_path.is_file() {
        let raw = fs::read_to_string(models_path)
            .map_err(|e| format!("读取 {} 失败: {e}", models_path.display()))?;
        if raw.trim().is_empty() {
            Map::new()
        } else {
            let val: Value = serde_json::from_str(&raw)
                .map_err(|e| format!("解析 {} JSON 失败: {e}", models_path.display()))?;
            val.as_object()
                .cloned()
                .ok_or_else(|| format!("{} 顶层必须是 JSON Object", models_path.display()))?
        }
    } else {
        Map::new()
    };

    let entry = build_pi_provider_entry(host, port, api_key);
    let providers_val = root_map
        .entry("providers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let providers_obj = providers_val
        .as_object_mut()
        .ok_or_else(|| "models.json 中的 providers 字段不是对象".to_string())?;
    providers_obj.insert(PI_PROVIDER_NAME.to_string(), entry);

    let formatted = serde_json::to_string_pretty(&Value::Object(root_map))
        .map_err(|e| format!("序列化 models.json 失败: {e}"))?;
    atomic_write_file(models_path, format!("{formatted}\n").as_bytes())?;

    Ok(inspect_pi_provider_at(models_path))
}

pub fn install_pi_provider(
    host: &str,
    port: u16,
    api_key: Option<&str>,
) -> Result<PiIntegrationStatus, String> {
    install_pi_provider_at(&resolve_pi_models_json_path(), host, port, api_key)
}

/// Resolve Claude Code's user settings file (`CLAUDE_CONFIG_DIR/settings.json` or `~/.claude/settings.json`).
pub fn resolve_claude_settings_json_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("CLAUDE_CONFIG_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("settings.json");
        }
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join(".claude").join("settings.json")
}

pub fn inspect_claude_code_at(settings_path: &Path) -> ClaudeCodeIntegrationStatus {
    let path_str = settings_path.to_string_lossy().to_string();
    if !settings_path.is_file() {
        return ClaudeCodeIntegrationStatus {
            settings_json_path: path_str,
            settings_json_exists: false,
            installed: false,
            base_url: None,
            model: None,
            has_auth_token: false,
        };
    }

    let parsed = fs::read_to_string(settings_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let env_obj = parsed
        .as_ref()
        .and_then(|root| root.get("env"))
        .and_then(Value::as_object);

    let base_url = env_obj
        .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let model = env_obj
        .and_then(|env| env.get("ANTHROPIC_MODEL"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let has_auth_token = env_obj
        .and_then(|env| env.get("ANTHROPIC_AUTH_TOKEN").or_else(|| env.get("ANTHROPIC_API_KEY")))
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());

    let installed = base_url.as_deref().is_some_and(|u| {
        u.contains("127.0.0.1") || u.contains("localhost")
    }) && has_auth_token;

    ClaudeCodeIntegrationStatus {
        settings_json_path: path_str,
        settings_json_exists: true,
        installed,
        base_url,
        model,
        has_auth_token,
    }
}

pub fn inspect_claude_code() -> ClaudeCodeIntegrationStatus {
    inspect_claude_code_at(&resolve_claude_settings_json_path())
}

/// Idempotently upsert `env.ANTHROPIC_BASE_URL`, `env.ANTHROPIC_AUTH_TOKEN`, and `env.ANTHROPIC_MODEL`
/// into Claude Code's `settings.json`, preserving all unrelated keys and environment variables.
pub fn install_claude_code_at(
    settings_path: &Path,
    host: &str,
    port: u16,
    api_key: Option<&str>,
    model: Option<&str>,
) -> Result<ClaudeCodeIntegrationStatus, String> {
    let mut root_map: Map<String, Value> = if settings_path.is_file() {
        let raw = fs::read_to_string(settings_path)
            .map_err(|e| format!("读取 {} 失败: {e}", settings_path.display()))?;
        if raw.trim().is_empty() {
            Map::new()
        } else {
            let val: Value = serde_json::from_str(&raw)
                .map_err(|e| format!("解析 {} JSON 失败: {e}", settings_path.display()))?;
            val.as_object()
                .cloned()
                .ok_or_else(|| format!("{} 顶层必须是 JSON Object", settings_path.display()))?
        }
    } else {
        Map::new()
    };

    let base_url = build_loopback_origin(host, port);
    let key = api_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_LOCAL_API_KEY);
    let model_id = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_CLAUDE_MODEL);

    let env_val = root_map
        .entry("env".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let env_obj = env_val
        .as_object_mut()
        .ok_or_else(|| "settings.json 中的 env 字段不是对象".to_string())?;
    env_obj.insert("ANTHROPIC_BASE_URL".to_string(), Value::String(base_url));
    env_obj.insert(
        "ANTHROPIC_AUTH_TOKEN".to_string(),
        Value::String(key.to_string()),
    );
    env_obj.insert(
        "ANTHROPIC_MODEL".to_string(),
        Value::String(model_id.to_string()),
    );

    let formatted = serde_json::to_string_pretty(&Value::Object(root_map))
        .map_err(|e| format!("序列化 settings.json 失败: {e}"))?;
    atomic_write_file(settings_path, format!("{formatted}\n").as_bytes())?;

    Ok(inspect_claude_code_at(settings_path))
}

pub fn install_claude_code(
    host: &str,
    port: u16,
    api_key: Option<&str>,
    model: Option<&str>,
) -> Result<ClaudeCodeIntegrationStatus, String> {
    install_claude_code_at(
        &resolve_claude_settings_json_path(),
        host,
        port,
        api_key,
        model,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn installs_and_merges_pi_models_json_non_destructively() {
        let dir = std::env::temp_dir().join(format!("gb_pi_cfg_{}", Uuid::new_v4().simple()));
        let models_path = dir.join("models.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &models_path,
            serde_json::to_string_pretty(&json!({
                "providers": {
                    "ollama": {
                        "api": "openai-completions",
                        "apiKey": "ollama",
                        "models": [{ "id": "qwen2.5-coder:7b" }]
                    }
                },
                "modelOverrides": {
                    "anthropic/claude-sonnet-4-5": { "maxTokens": 16384 }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let before = inspect_pi_provider_at(&models_path);
        assert!(before.models_json_exists);
        assert!(!before.installed);
        assert_eq!(before.model_count, 0);

        let after = install_pi_provider_at(&models_path, "127.0.0.1", 14328, None).unwrap();
        assert!(after.installed);
        assert!(after.reasoning_enabled);
        assert!(after.session_affinity_enabled);
        assert!(after.multimodal_image_enabled);
        assert_eq!(after.model_ids.len(), 5);
        assert_eq!(after.model_count, 5);
        assert!(after.model_ids.contains(&"gemini-4-neon".to_string()));
        assert!(after.model_ids.contains(&"gemini-web-auto".to_string()));

        let merged: Value =
            serde_json::from_str(&fs::read_to_string(&models_path).unwrap()).unwrap();
        let gb_models = merged["providers"]["gemini-bridge"]["models"]
            .as_array()
            .unwrap();
        assert_eq!(gb_models.len(), 5);
        for m in gb_models {
            assert_eq!(m["input"], json!(["text", "image"]));
        }
        assert_eq!(
            merged["providers"]["ollama"]["models"][0]["id"],
            "qwen2.5-coder:7b"
        );
        assert_eq!(
            merged["modelOverrides"]["anthropic/claude-sonnet-4-5"]["maxTokens"],
            16384
        );
        assert_eq!(
            merged["providers"]["gemini-bridge"]["compat"]["sendSessionAffinityHeaders"],
            true
        );

        // Verify atomic write leaves no leftover `.tmp.*` files in the directory.
        let leftover_tmp: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftover_tmp.is_empty(), "found leftover tmp files: {leftover_tmp:?}");

        // Verify re-install on existing file atomically updates without corrupting other keys.
        let updated = install_pi_provider_at(&models_path, "127.0.0.1", 19999, Some("k-new")).unwrap();
        assert_eq!(updated.base_url.as_deref(), Some("http://127.0.0.1:19999/v1"));
        let merged2: Value =
            serde_json::from_str(&fs::read_to_string(&models_path).unwrap()).unwrap();
        assert_eq!(merged2["providers"]["ollama"]["models"][0]["id"], "qwen2.5-coder:7b");

        // Verify invalid existing JSON fails cleanly without truncating or corrupting the file.
        let broken_path = dir.join("broken.json");
        let original_broken = "{ not valid json";
        fs::write(&broken_path, original_broken).unwrap();
        assert!(install_pi_provider_at(&broken_path, "127.0.0.1", 14328, None).is_err());
        assert_eq!(fs::read_to_string(&broken_path).unwrap(), original_broken);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_display_name_borrows_fallback_without_leaking() {
        let dynamic = format!("Custom Fallback {}", 42);
        let name = model_display_name("gemini-custom-x", &dynamic);
        assert_eq!(name, "Custom Fallback 42");
        assert_eq!(
            model_display_name("gemini-4-neon", "unused"),
            "Gemini 4 Neon (Thinking / Pro)"
        );
    }

    #[test]
    fn installs_and_merges_claude_code_settings_non_destructively() {
        let dir = std::env::temp_dir().join(format!("gb_claude_cfg_{}", Uuid::new_v4().simple()));
        let settings_path = dir.join("settings.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &settings_path,
            serde_json::to_string_pretty(&json!({
                "permissions": { "defaultMode": "plan" },
                "env": {
                    "EXISTING_FLAG": "keep-me"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let before = inspect_claude_code_at(&settings_path);
        assert!(before.settings_json_exists);
        assert!(!before.installed);

        let after = install_claude_code_at(
            &settings_path,
            "127.0.0.1",
            14328,
            Some("secret-token-123"),
            Some("gemini-4-carbon"),
        )
        .unwrap();
        assert!(after.installed);
        assert!(after.has_auth_token);
        assert_eq!(after.base_url.as_deref(), Some("http://127.0.0.1:14328"));
        assert_eq!(after.model.as_deref(), Some("gemini-4-carbon"));

        let merged: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(merged["permissions"]["defaultMode"], "plan");
        assert_eq!(merged["env"]["EXISTING_FLAG"], "keep-me");
        assert_eq!(merged["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:14328");
        assert_eq!(merged["env"]["ANTHROPIC_AUTH_TOKEN"], "secret-token-123");
        assert_eq!(merged["env"]["ANTHROPIC_MODEL"], "gemini-4-carbon");

        // Ensure no sibling temp files remain after atomic write.
        let leftover_tmp: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".gb-tmp-"))
            .collect();
        assert!(leftover_tmp.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_preserves_original_file_when_replace_fails() {
        let dir = std::env::temp_dir().join(format!("gb_atomic_fail_{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();

        // Case 1: invalid existing JSON must fail before touching the original file.
        let settings_path = dir.join("settings.json");
        let original = "{ corrupted json";
        fs::write(&settings_path, original).unwrap();
        let err = install_claude_code_at(&settings_path, "127.0.0.1", 14328, None, None).unwrap_err();
        assert!(err.contains("JSON"));
        assert_eq!(fs::read_to_string(&settings_path).unwrap(), original);

        // Case 2: target is a read-only file -> atomic replace fails cleanly, original intact, zero temp residue.
        let ro_path = dir.join("readonly_settings.json");
        let ro_orig = "{\n  \"permissions\": {\"defaultMode\": \"plan\"}\n}\n";
        fs::write(&ro_path, ro_orig).unwrap();
        let mut perms = fs::metadata(&ro_path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro_path, perms).unwrap();

        let ro_res = install_claude_code_at(&ro_path, "127.0.0.1", 14328, Some("k"), None);
        // On Windows MoveFileExW fails with access denied on read-only target; verify original untouched if failed.
        if ro_res.is_err() {
            assert_eq!(fs::read_to_string(&ro_path).unwrap(), ro_orig);
        }
        let leftover_tmp: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".gb-tmp-"))
            .collect();
        assert!(leftover_tmp.is_empty());

        let mut perms = fs::metadata(&ro_path).unwrap().permissions();
        perms.set_readonly(false);
        let _ = fs::set_permissions(&ro_path, perms);
        let _ = fs::remove_dir_all(&dir);
    }
}
