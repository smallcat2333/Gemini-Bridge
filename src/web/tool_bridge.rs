use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Unified tool definition normalized from OpenAI or Anthropic schemas.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Unified parsed tool call extracted from Gemini's fenced JSON response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// Detect lightweight auxiliary "generate a short title" requests from coding agents
/// so they can be answered locally without consuming Gemini Web quota or creating stray chats.
pub fn maybe_generate_local_title(system_text: &str, user_text: &str) -> Option<String> {
    let sys_lower = system_text.to_ascii_lowercase();
    let user_lower = user_text.to_ascii_lowercase();
    let looks_like_title_req = sys_lower.contains("generate a concise title")
        || sys_lower.contains("generate a short title")
        || sys_lower.contains("conversation title")
        || sys_lower.contains("title for this conversation")
        || user_lower.starts_with("generate a title")
        || user_lower.starts_with("summarize this conversation into a short title");

    if !looks_like_title_req {
        return None;
    }

    let cleaned: String = user_text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("Coding Session")
        .trim()
        .chars()
        .take(48)
        .collect();

    if cleaned.is_empty() {
        Some("Coding Session".to_string())
    } else {
        Some(cleaned)
    }
}

/// Fallback timeout (seconds) injected when a tool schema declares a numeric `timeout`
/// parameter and the model omits it (or provides a non-positive/invalid value).
/// Valid positive timeouts explicitly chosen by the model are NEVER capped.
pub const DEFAULT_FALLBACK_TOOL_TIMEOUT_SECS: u64 = 60;

/// Returns true if the tool's JSON Schema declares a numeric `timeout` parameter.
pub fn tool_supports_timeout(tool: &ToolSpec) -> bool {
    let Some(prop) = tool
        .parameters
        .get("properties")
        .and_then(|p| p.get("timeout"))
    else {
        return false;
    };
    json_schema_allows_number(prop)
}

fn json_schema_allows_number(schema: &Value) -> bool {
    if let Some(t) = schema.get("type").and_then(|v| v.as_str()) {
        if t == "number" || t == "integer" {
            return true;
        }
    }
    if let Some(arr) = schema.get("type").and_then(|v| v.as_array()) {
        if arr
            .iter()
            .filter_map(|v| v.as_str())
            .any(|t| t == "number" || t == "integer")
        {
            return true;
        }
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(variants) = schema.get(key).and_then(|v| v.as_array()) {
            if variants.iter().any(json_schema_allows_number) {
                return true;
            }
        }
    }
    false
}

/// Build a compact Tool Call Bridge instruction header that avoids raw XML tag swallowing
/// in Gemini Web's Markdown renderer by requiring fenced ```json blocks.
pub fn build_tool_bridge_instructions(tools: &[ToolSpec]) -> String {
    if tools.is_empty() {
        return String::new();
    }

    let has_timeout_tool = tools.iter().any(tool_supports_timeout);
    let mut out = String::from(
        "=== LOCAL CLIENT TOOLS ===\n\
The following tools execute on the user's local machine (no call limit). \
Do NOT use built-in web search or internal sandbox tools when a local tool applies.\n\
Whenever you need to invoke one or more local tools, output ONLY a fenced ```json code block \
matching this exact schema (no prose outside the block):\n\
```json\n\
{\n  \"tool_calls\": [\n    { \"name\": \"<tool_name>\", \"arguments\": { } }\n  ]\n}\n\
```\n\
Do not emit duplicate identical tool calls in the same `tool_calls` array.\n",
    );

    if has_timeout_tool {
        out.push_str(
            "For tools that accept a `timeout` parameter (such as `bash`), ALWAYS estimate the expected runtime and pass an explicit positive `timeout` in seconds \
(e.g., 15-30 for quick checks, 120-600+ for builds/installs/media encoding; no hard ceiling for genuinely long tasks). \
On Windows, prefer targeted lookups (e.g. `where.exe`) over broad scans like `find /c/Users /c/Program*`.\n",
        );
    }

    out.push_str(
        "When you are ready to give the final answer to the user, respond in normal plain text or Markdown without a `tool_calls` JSON block.\n\n\
Available tools:\n",
    );

    for tool in tools {
        let params_compact = serde_json::to_string(&tool.parameters).unwrap_or_else(|_| "{}".into());
        out.push_str(&format!(
            "- `{}`: {}\n  parameters: {}\n",
            tool.name,
            tool.description.trim().replace('\n', " "),
            params_compact
        ));
    }
    out.push_str("=== END LOCAL CLIENT TOOLS ===\n\n");
    out
}

/// Extract structured tool calls from Gemini's reply text (without schema-based timeout fallback).
#[allow(dead_code)]
pub fn extract_tool_calls(reply: &str) -> (String, Vec<ParsedToolCall>) {
    extract_tool_calls_with_specs(reply, &[], DEFAULT_FALLBACK_TOOL_TIMEOUT_SECS)
}

/// Extract structured tool calls from Gemini's reply text, deduplicate identical calls in the same
/// turn, clean Gemini Web's interactive JSON Tree viewer noise, and inject `fallback_timeout_secs`
/// only when a tool declares `timeout` in its schema and the model omitted or invalidated it.
pub fn extract_tool_calls_with_specs(
    reply: &str,
    tools: &[ToolSpec],
    fallback_timeout_secs: u64,
) -> (String, Vec<ParsedToolCall>) {
    let mut parsed_calls = Vec::new();
    let mut remaining_text = reply.to_string();

    let mut search_from = 0usize;
    while let Some(rel_start) = reply[search_from..].find("```") {
        let fence_start = search_from + rel_start;
        let after_fence = fence_start + 3;
        let line_end = match reply[after_fence..].find('\n') {
            Some(off) => after_fence + off,
            None => break,
        };
        let lang = reply[after_fence..line_end].trim().to_ascii_lowercase();
        let body_start = line_end + 1;
        let Some(rel_close) = reply[body_start..].find("```") else {
            break;
        };
        let body_end = body_start + rel_close;
        let full_block_end = body_end + 3;
        search_from = full_block_end;

        if !lang.is_empty() && lang != "json" && lang != "tool_call" {
            continue;
        }

        let body = reply[body_start..body_end].trim();
        if let Ok(val) = serde_json::from_str::<Value>(body) {
            let calls = parse_tool_calls_value(&val);
            if !calls.is_empty() {
                parsed_calls.extend(calls);
                let block_slice = &reply[fence_start..full_block_end];
                remaining_text = remaining_text.replacen(block_slice, "", 1);
            }
        }
    }

    let cleaned = if !parsed_calls.is_empty() {
        strip_json_viewer_noise(&remaining_text)
    } else {
        remaining_text.trim().to_string()
    };

    let deduped = deduplicate_tool_calls(parsed_calls);
    let guarded = apply_timeout_fallback(deduped, tools, fallback_timeout_secs);

    (cleaned, guarded)
}

/// Remove Gemini Web's interactive JSON viewer UI residue (e.g., `JSON`, `Tree 代码{Copy path...`)
/// that can leak around a stripped `tool_calls` fenced JSON block.
pub fn strip_json_viewer_noise(text: &str) -> String {
    let mut kept = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            kept.push(line);
            continue;
        }
        // Bare code-block language header left behind after stripping ```json ... ```
        if trimmed.eq_ignore_ascii_case("json") || trimmed.eq_ignore_ascii_case("tool_call") {
            continue;
        }
        // Gemini Web interactive JSON Tree viewer leak:
        // e.g. `Tree 代码{Copy pathtool_calls: [Copy path0: {Copy pathname: "bash"...`
        let has_tree_marker = trimmed.contains("Copy path")
            || trimmed.starts_with("Tree 代码")
            || trimmed.starts_with("Tree Code")
            || trimmed.eq("Tree")
            || trimmed.eq("代码");
        if has_tree_marker
            && (trimmed.contains("tool_calls")
                || trimmed.contains("Copy path")
                || trimmed.starts_with("Tree 代码")
                || trimmed.starts_with("Tree Code"))
        {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n").trim().to_string()
}

fn canonical_json_key(val: &Value) -> String {
    match val {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json_key(&map[*k]));
            }
            out.push('}');
            out
        }
        Value::Array(arr) => {
            let mut out = String::from("[");
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json_key(item));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn deduplicate_tool_calls(calls: Vec<ParsedToolCall>) -> Vec<ParsedToolCall> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(calls.len());
    for call in calls {
        let sig = format!("{}\0{}", call.name, canonical_json_key(&call.arguments));
        if seen.insert(sig) {
            out.push(call);
        }
    }
    out
}

/// Inject `fallback_timeout_secs` ONLY when the tool schema declares a numeric `timeout` field
/// and the model omitted it or provided a non-positive/invalid value.
/// Valid positive timeouts provided by the model are preserved verbatim with NO hard upper cap.
fn apply_timeout_fallback(
    mut calls: Vec<ParsedToolCall>,
    tools: &[ToolSpec],
    fallback_timeout_secs: u64,
) -> Vec<ParsedToolCall> {
    if fallback_timeout_secs == 0 || tools.is_empty() {
        return calls;
    }

    for call in &mut calls {
        let supports_timeout = tools
            .iter()
            .find(|t| t.name == call.name)
            .map(tool_supports_timeout)
            .unwrap_or(false);
        if !supports_timeout {
            continue;
        }

        let Some(obj) = call.arguments.as_object_mut() else {
            continue;
        };

        let valid_existing = match obj.get("timeout") {
            Some(Value::Number(n)) => n.as_f64().map(|v| v.is_finite() && v > 0.0).unwrap_or(false),
            Some(Value::String(s)) => match s.trim().parse::<f64>() {
                Ok(v) if v.is_finite() && v > 0.0 => {
                    // Normalize valid numeric string to JSON number without capping it.
                    if let Some(num) = serde_json::Number::from_f64(v) {
                        obj.insert("timeout".to_string(), Value::Number(num));
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            },
            _ => false,
        };

        if !valid_existing {
            obj.insert(
                "timeout".to_string(),
                Value::Number(serde_json::Number::from(fallback_timeout_secs)),
            );
        }
    }

    calls
}

fn parse_tool_calls_value(val: &Value) -> Vec<ParsedToolCall> {
    let mut out = Vec::new();

    if let Some(arr) = val.get("tool_calls").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(call) = parse_single_call(item) {
                out.push(call);
            }
        }
        return out;
    }

    if let Some(call) = parse_single_call(val) {
        out.push(call);
    }

    out
}

fn parse_single_call(item: &Value) -> Option<ParsedToolCall> {
    let name = item.get("name").and_then(|v| v.as_str())?.trim();
    if name.is_empty() {
        return None;
    }

    let arguments = match item.get("arguments").or_else(|| item.get("input")) {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone())),
        Some(other) => other.clone(),
        None => Value::Object(serde_json::Map::new()),
    };

    let id = item
        .get("id")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| format!("call_{}", Uuid::new_v4().simple()));

    Some(ParsedToolCall {
        id,
        name: name.to_string(),
        arguments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_tools() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "bash".into(),
                description: "Run a shell command".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" },
                        "timeout": { "type": "number" }
                    },
                    "required": ["command"]
                }),
            },
            ToolSpec {
                name: "read".into(),
                description: "Read a file".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" }
                    }
                }),
            },
        ]
    }

    #[test]
    fn injects_fallback_timeout_only_when_missing_or_invalid() {
        let tools = sample_tools();
        let reply = r#"```json
{
  "tool_calls": [
    { "name": "bash", "arguments": { "command": "echo hi" } },
    { "name": "bash", "arguments": { "command": "cargo build --release", "timeout": 1800 } },
    { "name": "bash", "arguments": { "command": "sleep 5", "timeout": 0 } },
    { "name": "read", "arguments": { "path": "Cargo.toml" } }
  ]
}
```"#;
        let (clean, calls) = extract_tool_calls_with_specs(reply, &tools, 60);
        assert!(clean.is_empty());
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0].arguments["timeout"], json!(60));
        // Model-estimated 1800s must NOT be capped.
        assert_eq!(calls[1].arguments["timeout"], json!(1800));
        assert_eq!(calls[2].arguments["timeout"], json!(60));
        assert!(calls[3].arguments.get("timeout").is_none());
    }

    #[test]
    fn deduplicates_identical_tool_calls_and_strips_json_tree_noise() {
        let tools = sample_tools();
        let reply = "JSON\n  Tree 代码{Copy pathtool_calls: [Copy path0: {Copy pathname: \"bash\"Copy patharguments: { ... }1 keyCopy path\n```json\n{\"tool_calls\":[{\"name\":\"bash\",\"arguments\":{\"command\":\"where.exe ffmpeg\"}},{\"name\":\"bash\",\"arguments\":{\"command\":\"where.exe ffmpeg\"}}]}\n```";
        let (clean, calls) = extract_tool_calls_with_specs(reply, &tools, 60);
        assert!(clean.is_empty(), "expected clean text to be empty, got: {clean:?}");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arguments["timeout"], json!(60));
    }
}
