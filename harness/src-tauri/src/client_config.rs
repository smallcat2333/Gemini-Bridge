use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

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
                "input": ["text"],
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

fn write_pretty_json_object(path: &Path, map: Map<String, Value>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
    }
    let formatted = serde_json::to_string_pretty(&Value::Object(map))
        .map_err(|e| format!("序列化 JSON 失败: {e}"))?;
    fs::write(path, format!("{formatted}\n"))
        .map_err(|e| format!("写入 {} 失败: {e}", path.display()))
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
        let pi = install_pi_at(&pi_path, None, 14328, Some("my-key")).unwrap();
        assert!(pi.installed);
        assert_eq!(pi.model_count, 5);
        assert_eq!(pi.base_url.as_deref(), Some("http://127.0.0.1:14328/v1"));

        let _ = fs::remove_dir_all(&dir);
    }
}
