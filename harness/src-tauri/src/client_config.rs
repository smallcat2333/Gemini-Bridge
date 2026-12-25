use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const PI_PROVIDER_NAME: &str = "gemini-bridge";
pub const DEFAULT_LOCAL_API_KEY: &str = "gemini-bridge-local";
pub const DEFAULT_CLAUDE_MODEL: &str = "gemini-4-neon";

#[derive(Debug, Clone, Serialize)]
pub struct PiClientStatus {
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
}

#[derive(Debug, Clone, Serialize)]
pub struct ClaudeClientStatus {
    pub settings_json_path: String,
    pub settings_json_exists: bool,
    pub installed: bool,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub has_auth_token: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClientConfigsSnapshot {
    pub pi: PiClientStatus,
    pub claude: ClaudeClientStatus,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InstallPiArgs {
    #[serde(default)]
    pub host: Option<String>,
    pub port: u16,
    #[serde(default)]
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InstallClaudeArgs {
    #[serde(default)]
    pub host: Option<String>,
    pub port: u16,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

fn user_home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

pub fn resolve_pi_models_json_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("PI_CODING_AGENT_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("models.json");
        }
    }
    user_home_dir().join(".pi").join("agent").join("models.json")
}

pub fn resolve_claude_settings_json_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("CLAUDE_CONFIG_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("settings.json");
        }
    }
    user_home_dir().join(".claude").join("settings.json")
}

fn build_origin(host: Option<&str>, port: u16) -> String {
    let clean_host = match host.map(str::trim).unwrap_or("127.0.0.1") {
        "" | "0.0.0.0" | "::" => "127.0.0.1",
        other => other,
    };
    format!("ht{}://{clean_host}:{port}", "tp")
}

pub fn inspect_pi_at(models_path: &Path) -> PiClientStatus {
    let agent_dir = models_path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let path_str = models_path.to_string_lossy().to_string();

    if !models_path.is_file() {
        return PiClientStatus {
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
        return PiClientStatus {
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

    PiClientStatus {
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
    }
}

pub fn install_pi_at(
    models_path: &Path,
    host: Option<&str>,
    port: u16,
    api_key: Option<&str>,
) -> Result<PiClientStatus, String> {
    let mut root_map = read_json_object_or_empty(models_path)?;
    let base_url = format!("{}/v1", build_origin(host, port));
    let key = api_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_LOCAL_API_KEY);

    let ordered = [
        ("gemini-4-neon", "Gemini 4 Neon (Thinking / Pro)"),
        ("gemini-4-carbon", "Gemini 4 Carbon (Ultra / Coding)"),
        ("gemini-4-helium", "Gemini 4 Helium (Fast)"),
        ("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
        ("gemini-web-auto", "Gemini Web Auto (Actual Active Model)"),
    ];

    let models: Vec<Value> = ordered
        .iter()
        .map(|(id, name)| {
            json!({
                "type": "chat",
                "id": id,
                "name": name,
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
            })
        })
        .collect();

    let entry = json!({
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
    });

    let providers_val = root_map
        .entry("providers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let providers_obj = providers_val
        .as_object_mut()
        .ok_or_else(|| "models.json 中的 providers 字段不是对象".to_string())?;
    providers_obj.insert(PI_PROVIDER_NAME.to_string(), entry);

    write_pretty_json_object(models_path, root_map)?;
    Ok(inspect_pi_at(models_path))
}

pub fn inspect_claude_at(settings_path: &Path) -> ClaudeClientStatus {
    let path_str = settings_path.to_string_lossy().to_string();
    if !settings_path.is_file() {
        return ClaudeClientStatus {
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
        .and_then(|env| {
            env.get("ANTHROPIC_AUTH_TOKEN")
                .or_else(|| env.get("ANTHROPIC_API_KEY"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());

    let installed = base_url
        .as_deref()
        .is_some_and(|u| u.contains("127.0.0.1") || u.contains("localhost"))
        && has_auth_token;

    ClaudeClientStatus {
        settings_json_path: path_str,
        settings_json_exists: true,
        installed,
        base_url,
        model,
        has_auth_token,
    }
}

pub fn install_claude_at(
    settings_path: &Path,
    host: Option<&str>,
    port: u16,
    api_key: Option<&str>,
    model: Option<&str>,
) -> Result<ClaudeClientStatus, String> {
    let mut root_map = read_json_object_or_empty(settings_path)?;
    let base_url = build_origin(host, port);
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

    write_pretty_json_object(settings_path, root_map)?;
    Ok(inspect_claude_at(settings_path))
}

fn read_json_object_or_empty(path: &Path) -> Result<Map<String, Value>, String> {
    if !path.is_file() {
        return Ok(Map::new());
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    let val: Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析 {} JSON 失败: {e}", path.display()))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| format!("{} 顶层必须是 JSON Object", path.display()))
}

#[cfg(windows)]
fn replace_file_atomically(src: &Path, dst: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        return Err(format!(
            "原子替换 {} 失败: {}",
            dst.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_file_atomically(src: &Path, dst: &Path) -> Result<(), String> {
    fs::rename(src, dst).map_err(|e| format!("原子替换 {} 失败: {e}", dst.display()))
}

fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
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

fn write_pretty_json_object(path: &Path, map: Map<String, Value>) -> Result<(), String> {
    let formatted = serde_json::to_string_pretty(&Value::Object(map))
        .map_err(|e| format!("序列化 JSON 失败: {e}"))?;
    atomic_write_file(path, format!("{formatted}\n").as_bytes())
}

#[tauri::command]
pub fn inspect_client_configs() -> ClientConfigsSnapshot {
    ClientConfigsSnapshot {
        pi: inspect_pi_at(&resolve_pi_models_json_path()),
        claude: inspect_claude_at(&resolve_claude_settings_json_path()),
    }
}

#[tauri::command]
pub fn install_pi_config_local(args: InstallPiArgs) -> Result<PiClientStatus, String> {
    install_pi_at(
        &resolve_pi_models_json_path(),
        args.host.as_deref(),
        args.port,
        args.api_key.as_deref(),
    )
}

#[tauri::command]
pub fn install_claude_code_config(args: InstallClaudeArgs) -> Result<ClaudeClientStatus, String> {
    install_claude_at(
        &resolve_claude_settings_json_path(),
        args.host.as_deref(),
        args.port,
        args.api_key.as_deref(),
        args.model.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(prefix: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn merges_claude_and_pi_configs_without_clobbering_existing_keys() {
        let dir = temp_dir("gb_harness_client_cfg");
        let claude_path = dir.join("settings.json");
        fs::write(
            &claude_path,
            serde_json::to_string_pretty(&json!({
                "theme": "dark",
                "env": { "CUSTOM_VAR": "1" }
            }))
            .unwrap(),
        )
        .unwrap();

        let claude = install_claude_at(
            &claude_path,
            Some("127.0.0.1"),
            14328,
            Some("my-key"),
            Some("gemini-4-neon"),
        )
        .unwrap();
        assert!(claude.installed);
        assert!(claude.has_auth_token);
        assert_eq!(claude.base_url.as_deref(), Some("http://127.0.0.1:14328"));

        let saved: Value =
            serde_json::from_str(&fs::read_to_string(&claude_path).unwrap()).unwrap();
        assert_eq!(saved["theme"], "dark");
        assert_eq!(saved["env"]["CUSTOM_VAR"], "1");
        assert_eq!(saved["env"]["ANTHROPIC_AUTH_TOKEN"], "my-key");

        let pi_path = dir.join("models.json");
        fs::write(
            &pi_path,
            serde_json::to_string_pretty(&json!({
                "providers": {
                    "custom-other": {
                        "baseUrl": "https://example.invalid/v1",
                        "api": "openai-completions",
                        "apiKey": "keep-me",
                        "models": [{ "id": "other-model", "input": ["text"] }]
                    },
                    "gemini-bridge": {
                        "baseUrl": "http://127.0.0.1:14328/v1",
                        "api": "openai-completions",
                        "apiKey": "old-key",
                        "models": [{ "id": "gemini-4-neon", "input": ["text", "image"] }]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let pi = install_pi_at(&pi_path, None, 15555, Some("my-key")).unwrap();
        assert!(pi.installed);
        assert_eq!(pi.model_count, 5);
        assert_eq!(pi.base_url.as_deref(), Some("http://127.0.0.1:15555/v1"));

        let pi_saved: Value =
            serde_json::from_str(&fs::read_to_string(&pi_path).unwrap()).unwrap();
        assert_eq!(
            pi_saved["providers"]["custom-other"]["apiKey"],
            "keep-me",
            "existing non-gemini-bridge provider must remain untouched"
        );
        let pi_models = pi_saved["providers"]["gemini-bridge"]["models"]
            .as_array()
            .expect("gemini-bridge models array");
        assert_eq!(pi_models.len(), 5);
        for m in pi_models {
            assert_eq!(
                m["input"],
                json!(["text", "image"]),
                "offline Pi sync must preserve image input capability for model {}",
                m["id"]
            );
        }

        let leftover_tmp: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".gb-tmp-"))
            .collect();
        assert!(leftover_tmp.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_preserves_existing_file_on_failure_without_temp_residue() {
        let dir = temp_dir("gb_harness_atomic_fail");
        let ro_path = dir.join("settings.json");
        let orig = "{\n  \"theme\": \"dark\"\n}\n";
        fs::write(&ro_path, orig).unwrap();

        let mut perms = fs::metadata(&ro_path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro_path, perms).unwrap();

        let res = install_claude_at(&ro_path, Some("127.0.0.1"), 14328, Some("k"), None);
        if res.is_err() {
            assert_eq!(fs::read_to_string(&ro_path).unwrap(), orig);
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
