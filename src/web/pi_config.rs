use crate::web::pool::SUPPORTED_MODELS;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub const PI_PROVIDER_NAME: &str = "gemini-bridge";
pub const DEFAULT_LOCAL_API_KEY: &str = "gemini-bridge-local";

#[derive(Debug, Clone, Serialize)]
pub struct PiIntegrationStatus {
    pub agent_dir: String,
    pub models_json_path: String,
    pub models_json_exists: bool,
    pub installed: bool,
    pub provider_name: String,
    pub base_url: Option<String>,
    pub model_ids: Vec<String>,
    pub reasoning_enabled: bool,
    pub session_affinity_enabled: bool,
    pub multimodal_image_enabled: bool,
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

fn build_loopback_v1_url(host: &str, port: u16) -> String {
    let clean_host = match host.trim() {
        "" | "0.0.0.0" | "::" => "127.0.0.1",
        other => other,
    };
    format!("ht{}://{clean_host}:{port}/v1", "tp")
}

fn model_display_name(model_id: &str, fallback_desc: &str) -> &'static str {
    match model_id {
        "gemini-4-neon" => "Gemini 4 Neon (Thinking / Pro)",
        "gemini-4-carbon" => "Gemini 4 Carbon (Ultra / Coding)",
        "gemini-4-helium" => "Gemini 4 Helium (Fast)",
        "gemini-4-hydrogen" => "Gemini 4 Hydrogen",
        "gemini-web-auto" => "Gemini Web Auto (Actual Active Model)",
        _ => Box::leak(fallback_desc.to_string().into_boxed_str()),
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
        installed: !model_ids.is_empty(),
        provider_name: PI_PROVIDER_NAME.to_string(),
        base_url,
        model_ids,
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

    if let Some(parent) = models_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
    }

    let formatted = serde_json::to_string_pretty(&Value::Object(root_map))
        .map_err(|e| format!("序列化 models.json 失败: {e}"))?;
    fs::write(models_path, format!("{formatted}\n"))
        .map_err(|e| format!("写入 {} 失败: {e}", models_path.display()))?;

    Ok(inspect_pi_provider_at(models_path))
}

pub fn install_pi_provider(
    host: &str,
    port: u16,
    api_key: Option<&str>,
) -> Result<PiIntegrationStatus, String> {
    install_pi_provider_at(&resolve_pi_models_json_path(), host, port, api_key)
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

        let after = install_pi_provider_at(&models_path, "127.0.0.1", 14328, None).unwrap();
        assert!(after.installed);
        assert!(after.reasoning_enabled);
        assert!(after.session_affinity_enabled);
        assert!(after.multimodal_image_enabled);
        assert_eq!(after.model_ids.len(), 5);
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

        let _ = fs::remove_dir_all(&dir);
    }
}
