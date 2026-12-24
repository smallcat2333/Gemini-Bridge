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

/// Build a compact Tool Call Bridge instruction header that avoids raw XML tag swallowing
/// in Gemini Web's Markdown renderer by requiring fenced ```json blocks.
pub fn build_tool_bridge_instructions(tools: &[ToolSpec]) -> String {
    if tools.is_empty() {
        return String::new();
    }

    let mut out = String::from(
        "=== LOCAL CLIENT TOOLS ===\n\
The following tools execute on the user's local machine (no call limit). \
Do NOT use built-in web search or internal sandbox tools when a local tool applies.\n\
Whenever you need to invoke one or more local tools, output ONLY a fenced ```json code block \
matching this exact schema (no prose outside the block):\n\
```json\n\
{\n  \"tool_calls\": [\n    { \"name\": \"<tool_name>\", \"arguments\": { } }\n  ]\n}\n\
```\n\
When you are ready to give the final answer to the user, respond in normal plain text or Markdown without a `tool_calls` JSON block.\n\n\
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

/// Extract structured tool calls from Gemini's reply text.
/// Supports fenced ```json blocks containing `{"tool_calls": [...]}` or a single `{"name": ..., "arguments": ...}`.
pub fn extract_tool_calls(reply: &str) -> (String, Vec<ParsedToolCall>) {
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

    (remaining_text.trim().to_string(), parsed_calls)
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
