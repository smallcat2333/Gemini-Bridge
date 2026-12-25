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

/// Normalized tool_choice constraint shared by OpenAI & Anthropic protocols.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Specific(String),
}

/// Effective tool calling directive for a single turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolChoiceDirective {
    pub choice: ToolChoice,
    pub disable_parallel: bool,
}

impl Default for ToolChoiceDirective {
    fn default() -> Self {
        Self {
            choice: ToolChoice::Auto,
            disable_parallel: false,
        }
    }
}

/// Parse OpenAI `tool_choice` (`"auto" | "none" | "required" | { type: "function", function: { name } }`)
/// together with `parallel_tool_calls`.
pub fn parse_openai_tool_choice(
    val: Option<&Value>,
    parallel_tool_calls: Option<bool>,
) -> ToolChoiceDirective {
    let mut disable_parallel = parallel_tool_calls == Some(false);
    let choice = match val {
        None | Some(Value::Null) => ToolChoice::Auto,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "none" => ToolChoice::None,
            "required" | "any" => ToolChoice::Required,
            _ => ToolChoice::Auto,
        },
        Some(Value::Object(map)) => {
            if map
                .get("disable_parallel_tool_use")
                .and_then(|v| v.as_bool())
                == Some(true)
            {
                disable_parallel = true;
            }
            if let Some(name) = map
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ToolChoice::Specific(name.to_string())
            } else if let Some(name) = map
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ToolChoice::Specific(name.to_string())
            } else {
                match map
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "none" => ToolChoice::None,
                    "required" | "any" => ToolChoice::Required,
                    _ => ToolChoice::Auto,
                }
            }
        }
        _ => ToolChoice::Auto,
    };
    ToolChoiceDirective {
        choice,
        disable_parallel,
    }
}

/// Parse Anthropic `tool_choice` (`{ type: "auto" | "none" | "any" | "tool", name?, disable_parallel_tool_use? }`).
pub fn parse_anthropic_tool_choice(val: Option<&Value>) -> ToolChoiceDirective {
    let disable_parallel = val
        .and_then(|v| v.get("disable_parallel_tool_use"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let choice = match val {
        None | Some(Value::Null) => ToolChoice::Auto,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "none" => ToolChoice::None,
            "any" | "required" => ToolChoice::Required,
            _ => ToolChoice::Auto,
        },
        Some(Value::Object(map)) => {
            let kind = map
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            match kind.as_str() {
                "none" => ToolChoice::None,
                "any" | "required" => ToolChoice::Required,
                "tool" => map
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|n| ToolChoice::Specific(n.to_string()))
                    .unwrap_or(ToolChoice::Required),
                "auto" => ToolChoice::Auto,
                _ => map
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|n| ToolChoice::Specific(n.to_string()))
                    .unwrap_or(ToolChoice::Auto),
            }
        }
        _ => ToolChoice::Auto,
    };
    ToolChoiceDirective {
        choice,
        disable_parallel,
    }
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
#[allow(dead_code)]
pub fn build_tool_bridge_instructions(tools: &[ToolSpec]) -> String {
    build_tool_bridge_instructions_with_choice(tools, &ToolChoiceDirective::default())
}

/// Build Tool Call Bridge instructions honoring `tool_choice` (`none` / `auto` / `required` / specific tool)
/// and parallel tool use constraints.
pub fn build_tool_bridge_instructions_with_choice(
    tools: &[ToolSpec],
    directive: &ToolChoiceDirective,
) -> String {
    if tools.is_empty() || directive.choice == ToolChoice::None {
        return String::new();
    }

    let scoped_tools: Vec<&ToolSpec> = match &directive.choice {
        ToolChoice::Specific(target_name) => {
            let matched: Vec<&ToolSpec> =
                tools.iter().filter(|t| t.name == *target_name).collect();
            if matched.is_empty() {
                tools.iter().collect()
            } else {
                matched
            }
        }
        _ => tools.iter().collect(),
    };

    let has_timeout_tool = scoped_tools.iter().any(|t| tool_supports_timeout(t));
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

    match &directive.choice {
        ToolChoice::Required => {
            out.push_str(
                "MANDATORY TOOL CHOICE (required): You MUST invoke at least one of the listed local tools in this turn using the fenced ```json block. Do NOT answer in plain text without calling a tool.\n",
            );
        }
        ToolChoice::Specific(target_name) => {
            out.push_str(&format!(
                "MANDATORY TOOL CHOICE (specific): You MUST invoke the local tool `{target_name}` in this turn using the fenced ```json block. Do NOT call any other tool and do NOT answer in plain text without calling `{target_name}`.\n"
            ));
        }
        ToolChoice::Auto | ToolChoice::None => {}
    }

    if directive.disable_parallel {
        out.push_str("Emit at most ONE tool call in the `tool_calls` array for this turn.\n");
    }

    if has_timeout_tool {
        out.push_str(
            "For tools that accept a `timeout` parameter (such as `bash`), ALWAYS estimate the expected runtime and pass an explicit positive `timeout` in seconds \
(e.g., 15-30 for quick checks, 120-600+ for builds/installs/media encoding; no hard ceiling for genuinely long tasks). \
On Windows, prefer targeted lookups (e.g. `where.exe`) over broad scans like `find /c/Users /c/Program*`.\n",
        );
    }

    if matches!(directive.choice, ToolChoice::Auto) {
        out.push_str(
            "When you are ready to give the final answer to the user, respond in normal plain text or Markdown without a `tool_calls` JSON block.\n",
        );
    }

    out.push_str("\nAvailable tools:\n");

    for tool in scoped_tools {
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
#[allow(dead_code)]
pub fn extract_tool_calls_with_specs(
    reply: &str,
    tools: &[ToolSpec],
    fallback_timeout_secs: u64,
) -> (String, Vec<ParsedToolCall>) {
    extract_tool_calls_with_choice(
        reply,
        tools,
        fallback_timeout_secs,
        &ToolChoiceDirective::default(),
    )
}

/// Extract structured tool calls with `tool_choice` constraints and tolerant JSON recovery
/// (trailing commas, comments, unescaped raw newlines in strings, unclosed fences, bare JSON,
/// and OpenAI-style nested `function` objects).
pub fn extract_tool_calls_with_choice(
    reply: &str,
    tools: &[ToolSpec],
    fallback_timeout_secs: u64,
    directive: &ToolChoiceDirective,
) -> (String, Vec<ParsedToolCall>) {
    if directive.choice == ToolChoice::None {
        return (reply.trim().to_string(), Vec::new());
    }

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

        let allowed_lang = lang.is_empty()
            || matches!(
                lang.as_str(),
                "json" | "tool_call" | "jsonc" | "json5" | "javascript" | "js"
            );

        if let Some(rel_close) = reply[body_start..].find("```") {
            let body_end = body_start + rel_close;
            let full_block_end = body_end + 3;
            search_from = full_block_end;

            if !allowed_lang {
                continue;
            }

            let body = reply[body_start..body_end].trim();
            if let Some(val) = parse_json_lenient(body) {
                let calls = parse_tool_calls_value(&val);
                if !calls.is_empty() {
                    parsed_calls.extend(calls);
                    let block_slice = &reply[fence_start..full_block_end];
                    remaining_text = remaining_text.replacen(block_slice, "", 1);
                }
            }
        } else {
            // Tolerant recovery for unclosed opening ```json fence (e.g. model forgot trailing ```).
            if allowed_lang {
                let tail = &reply[body_start..];
                if let Some((obj_start, obj_end)) = find_balanced_json_object(tail) {
                    let candidate = tail[obj_start..obj_end].trim();
                    if let Some(val) = parse_json_lenient(candidate) {
                        let calls = parse_tool_calls_value(&val);
                        if !calls.is_empty() {
                            parsed_calls.extend(calls);
                            let block_slice = &reply[fence_start..body_start + obj_end];
                            remaining_text = remaining_text.replacen(block_slice, "", 1);
                        }
                    }
                }
            }
            break;
        }
    }

    // Fallback: bare unfenced JSON object containing `"tool_calls"` (or single known tool call).
    if parsed_calls.is_empty() {
        let mut scan = 0usize;
        while scan < reply.len() {
            let Some(rel_brace) = reply[scan..].find('{') else {
                break;
            };
            let abs_start = scan + rel_brace;
            let Some((0, rel_end)) = find_balanced_json_object(&reply[abs_start..]) else {
                scan = abs_start + 1;
                continue;
            };
            let abs_end = abs_start + rel_end;
            let candidate = &reply[abs_start..abs_end];
            let mut matched_span = false;
            if let Some(val) = parse_json_lenient(candidate) {
                let is_tool_calls_array = val
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .is_some();
                let calls = if is_tool_calls_array {
                    parse_tool_calls_value(&val)
                } else if !tools.is_empty() {
                    parse_single_call(&val)
                        .filter(|c| tools.iter().any(|t| t.name == c.name))
                        .into_iter()
                        .collect()
                } else {
                    Vec::new()
                };
                if !calls.is_empty() {
                    parsed_calls.extend(calls);
                    remaining_text = remaining_text.replacen(candidate, "", 1);
                    matched_span = true;
                }
            }
            scan = if matched_span { abs_end } else { abs_start + 1 };
        }
    }

    let cleaned = if !parsed_calls.is_empty() {
        strip_json_viewer_noise(&remaining_text)
    } else {
        remaining_text.trim().to_string()
    };

    let mut deduped = deduplicate_tool_calls(parsed_calls);

    match &directive.choice {
        ToolChoice::Specific(target_name) => {
            deduped.retain(|c| c.name == *target_name);
        }
        ToolChoice::Required if !tools.is_empty() => {
            deduped.retain(|c| tools.iter().any(|t| t.name == c.name));
        }
        _ => {}
    }
    if directive.disable_parallel && deduped.len() > 1 {
        deduped.truncate(1);
    }

    let guarded = apply_timeout_fallback(deduped, tools, fallback_timeout_secs);

    (cleaned, guarded)
}

/// Validate that extracted tool calls satisfy `tool_choice` (`required` / `specific`).
/// Returns `Err(reason)` if the model violated a mandatory tool constraint.
pub fn validate_tool_choice_result(
    calls: &[ParsedToolCall],
    tools: &[ToolSpec],
    directive: &ToolChoiceDirective,
) -> Result<(), String> {
    if tools.is_empty() {
        return Ok(());
    }
    match &directive.choice {
        ToolChoice::Auto | ToolChoice::None => Ok(()),
        ToolChoice::Required => {
            if calls.iter().any(|c| tools.iter().any(|t| t.name == c.name)) {
                Ok(())
            } else {
                Err("tool_choice=required violated: model did not invoke any declared tool"
                    .to_string())
            }
        }
        ToolChoice::Specific(target_name) => {
            if calls.iter().any(|c| c.name == *target_name) {
                Ok(())
            } else {
                Err(format!(
                    "tool_choice=specific({target_name}) violated: model did not invoke `{target_name}`"
                ))
            }
        }
    }
}

/// Decorate an incremental multi-turn `delta_prompt` with the current turn's `tool_choice`
/// constraint whenever the caller switches strategy (`none` / `required` / `specific` / single-call)
/// on an already-pinned Gemini Web session tab.
pub fn decorate_delta_prompt_with_tool_choice(
    delta: String,
    tools: &[ToolSpec],
    directive: &ToolChoiceDirective,
) -> String {
    let mut prefix = String::new();
    match &directive.choice {
        ToolChoice::None => {
            prefix.push_str(
                "[TOOL_CHOICE=NONE] Do NOT call any tools in this turn; respond directly in plain text or Markdown.\n\n",
            );
        }
        ToolChoice::Required if !tools.is_empty() => {
            let names = tools
                .iter()
                .map(|t| format!("`{}`", t.name))
                .collect::<Vec<_>>()
                .join(", ");
            prefix.push_str(&format!(
                "[TOOL_CHOICE=REQUIRED] You MUST invoke at least one local tool ({names}) in this turn using a fenced ```json `tool_calls` block. Do NOT answer in plain text without calling a tool.\n"
            ));
            if directive.disable_parallel {
                prefix.push_str("Emit at most ONE tool call in this turn.\n");
            }
            prefix.push('\n');
        }
        ToolChoice::Specific(target_name) if !tools.is_empty() => {
            prefix.push_str(&format!(
                "[TOOL_CHOICE=SPECIFIC] You MUST invoke the local tool `{target_name}` in this turn using a fenced ```json `tool_calls` block. Do NOT call any other tool and do NOT answer in plain text without calling `{target_name}`.\n"
            ));
            if let Some(tool) = tools.iter().find(|t| t.name == *target_name) {
                let params_compact =
                    serde_json::to_string(&tool.parameters).unwrap_or_else(|_| "{}".into());
                prefix.push_str(&format!(
                    "- `{}`: {}\n  parameters: {}\n",
                    tool.name,
                    tool.description.trim().replace('\n', " "),
                    params_compact
                ));
            }
            if directive.disable_parallel {
                prefix.push_str("Emit at most ONE tool call in this turn.\n");
            }
            prefix.push('\n');
        }
        ToolChoice::Auto if directive.disable_parallel && !tools.is_empty() => {
            prefix.push_str(
                "[TOOL_CHOICE] Emit at most ONE tool call in the `tool_calls` array if calling a tool in this turn.\n\n",
            );
        }
        _ => {}
    }

    if prefix.is_empty() {
        delta
    } else {
        format!("{prefix}{delta}")
    }
}

/// Find the byte span `(start, end)` of the first balanced `{ ... }` JSON object in `s`,
/// respecting double-quoted strings and escape sequences.
fn find_balanced_json_object(s: &str) -> Option<(usize, usize)> {
    let start = s.find('{')?;
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    for (rel_idx, ch) in s[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((start, start + rel_idx + ch.len_utf8()));
                }
            }
            _ => {}
        }
    }
    None
}

/// Strict-first JSON parser with tolerant repair for common LLM formatting glitches:
/// - `//` line comments and `/* ... */` block comments outside strings
/// - unescaped raw `\n`, `\r`, `\t` control characters inside string literals
/// - trailing commas before `}` or `]` outside strings
pub fn parse_json_lenient(input: &str) -> Option<Value> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return Some(val);
    }
    let repaired = repair_json_text(trimmed);
    serde_json::from_str::<Value>(&repaired).ok()
}

fn repair_json_text(input: &str) -> String {
    // Pass 1: strip // and /* */ comments outside strings; escape raw \n/\r/\t inside strings.
    let chars: Vec<char> = input.chars().collect();
    let mut pass1 = String::with_capacity(input.len() + 16);
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < chars.len() {
        let c = chars[i];
        if in_string {
            if escaped {
                pass1.push(c);
                escaped = false;
            } else if c == '\\' {
                pass1.push(c);
                escaped = true;
            } else if c == '"' {
                pass1.push(c);
                in_string = false;
            } else if c == '\n' {
                pass1.push_str("\\n");
            } else if c == '\r' {
                pass1.push_str("\\r");
            } else if c == '\t' {
                pass1.push_str("\\t");
            } else {
                pass1.push(c);
            }
            i += 1;
            continue;
        }

        if c == '"' {
            in_string = true;
            pass1.push(c);
            i += 1;
            continue;
        }

        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }

        pass1.push(c);
        i += 1;
    }

    // Pass 2: remove trailing commas before `}` or `]` outside strings.
    let p1_chars: Vec<char> = pass1.chars().collect();
    let mut pass2 = String::with_capacity(pass1.len());
    let mut j = 0;
    in_string = false;
    escaped = false;

    while j < p1_chars.len() {
        let c = p1_chars[j];
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            pass2.push(c);
            j += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            pass2.push(c);
            j += 1;
            continue;
        }
        if c == ',' {
            let mut k = j + 1;
            while k < p1_chars.len() && p1_chars[k].is_whitespace() {
                k += 1;
            }
            if k < p1_chars.len() && matches!(p1_chars[k], '}' | ']') {
                j += 1;
                continue;
            }
        }
        pass2.push(c);
        j += 1;
    }

    pass2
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
    let func_obj = item.get("function").filter(|v| v.is_object());
    let name = item
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| func_obj.and_then(|f| f.get("name")).and_then(|v| v.as_str()))?
        .trim();
    if name.is_empty() {
        return None;
    }

    let raw_args = item
        .get("arguments")
        .or_else(|| item.get("input"))
        .or_else(|| func_obj.and_then(|f| f.get("arguments").or_else(|| f.get("input"))));

    let arguments = match raw_args {
        Some(Value::String(s)) => {
            parse_json_lenient(s).unwrap_or_else(|| Value::String(s.clone()))
        }
        Some(other) => other.clone(),
        None => Value::Object(serde_json::Map::new()),
    };

    let id = item
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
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

    #[test]
    fn parses_openai_and_anthropic_tool_choice_variants() {
        assert_eq!(
            parse_openai_tool_choice(None, None),
            ToolChoiceDirective {
                choice: ToolChoice::Auto,
                disable_parallel: false,
            }
        );
        assert_eq!(
            parse_openai_tool_choice(Some(&json!("none")), None).choice,
            ToolChoice::None
        );
        assert_eq!(
            parse_openai_tool_choice(Some(&json!("required")), Some(false)),
            ToolChoiceDirective {
                choice: ToolChoice::Required,
                disable_parallel: true,
            }
        );
        assert_eq!(
            parse_openai_tool_choice(
                Some(&json!({"type": "function", "function": {"name": "read"}})),
                None
            )
            .choice,
            ToolChoice::Specific("read".into())
        );

        assert_eq!(
            parse_anthropic_tool_choice(Some(&json!({"type": "none"}))).choice,
            ToolChoice::None
        );
        assert_eq!(
            parse_anthropic_tool_choice(Some(&json!({"type": "any", "disable_parallel_tool_use": true}))),
            ToolChoiceDirective {
                choice: ToolChoice::Required,
                disable_parallel: true,
            }
        );
        assert_eq!(
            parse_anthropic_tool_choice(Some(&json!({"type": "tool", "name": "bash"}))).choice,
            ToolChoice::Specific("bash".into())
        );
    }

    #[test]
    fn tool_choice_none_required_specific_and_disable_parallel_are_enforced() {
        let tools = sample_tools();

        // none -> no instructions and no tool extraction
        let none_dir = ToolChoiceDirective {
            choice: ToolChoice::None,
            disable_parallel: false,
        };
        assert!(build_tool_bridge_instructions_with_choice(&tools, &none_dir).is_empty());
        let raw_reply = "```json\n{\"tool_calls\":[{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}]}\n```";
        let (clean_none, calls_none) =
            extract_tool_calls_with_choice(raw_reply, &tools, 60, &none_dir);
        assert!(calls_none.is_empty());
        assert!(clean_none.contains("tool_calls"));

        // required -> mandatory directive present
        let req_dir = ToolChoiceDirective {
            choice: ToolChoice::Required,
            disable_parallel: false,
        };
        let req_prompt = build_tool_bridge_instructions_with_choice(&tools, &req_dir);
        assert!(req_prompt.contains("MANDATORY TOOL CHOICE (required)"));

        // specific("read") -> narrows exposed tools & filters extracted calls
        let spec_dir = ToolChoiceDirective {
            choice: ToolChoice::Specific("read".into()),
            disable_parallel: true,
        };
        let spec_prompt = build_tool_bridge_instructions_with_choice(&tools, &spec_dir);
        assert!(spec_prompt.contains("MANDATORY TOOL CHOICE (specific)"));
        assert!(spec_prompt.contains("`read`"));
        assert!(!spec_prompt.contains("- `bash`:"));
        assert!(spec_prompt.contains("at most ONE tool call"));

        let mixed_reply = r#"```json
{
  "tool_calls": [
    { "name": "bash", "arguments": { "command": "ls" } },
    { "name": "read", "arguments": { "path": "a.rs" } },
    { "name": "read", "arguments": { "path": "b.rs" } }
  ]
}
```"#;
        let (_clean, filtered) = extract_tool_calls_with_choice(mixed_reply, &tools, 60, &spec_dir);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "read");
        assert_eq!(filtered[0].arguments["path"], json!("a.rs"));

        // specific("read") when model only calls wrong tool ("bash") -> 0 calls + validation error
        let wrong_only = r#"```json
{"tool_calls":[{"name":"bash","arguments":{"command":"ls"}}]}
```"#;
        let (_c_wrong, wrong_calls) =
            extract_tool_calls_with_choice(wrong_only, &tools, 60, &spec_dir);
        assert!(wrong_calls.is_empty(), "wrong tool must be dropped for specific tool_choice");
        assert!(validate_tool_choice_result(&wrong_calls, &tools, &spec_dir).is_err());

        // required when model only emits plain text -> validation error
        let (_c_plain, no_calls) =
            extract_tool_calls_with_choice("Just plain text", &tools, 60, &req_dir);
        assert!(no_calls.is_empty());
        assert!(validate_tool_choice_result(&no_calls, &tools, &req_dir).is_err());

        // required when model only emits an undeclared tool name -> dropped & validation error
        let undeclared_only = r#"```json
{"tool_calls":[{"name":"ghost_tool","arguments":{"x":1}}]}
```"#;
        let (_c_ghost, ghost_calls) =
            extract_tool_calls_with_choice(undeclared_only, &tools, 60, &req_dir);
        assert!(ghost_calls.is_empty(), "undeclared tool must not satisfy tool_choice=required");
        assert!(validate_tool_choice_result(&ghost_calls, &tools, &req_dir).is_err());

        // required when model mixes undeclared + declared tool -> keeps only declared tool
        let mixed_undeclared = r#"```json
{"tool_calls":[{"name":"ghost_tool","arguments":{"x":1}},{"name":"read","arguments":{"path":"Cargo.toml"}}]}
```"#;
        let (_c_mix, mix_calls) =
            extract_tool_calls_with_choice(mixed_undeclared, &tools, 60, &req_dir);
        assert_eq!(mix_calls.len(), 1);
        assert_eq!(mix_calls[0].name, "read");
        assert!(validate_tool_choice_result(&mix_calls, &tools, &req_dir).is_ok());

        // delta_prompt carries per-turn tool_choice switches
        let d_spec = decorate_delta_prompt_with_tool_choice("Continue".into(), &tools, &spec_dir);
        assert!(d_spec.contains("[TOOL_CHOICE=SPECIFIC]"));
        assert!(d_spec.contains("`read`"));
        let d_none = decorate_delta_prompt_with_tool_choice("Continue".into(), &tools, &none_dir);
        assert!(d_none.contains("[TOOL_CHOICE=NONE]"));
    }

    #[test]
    fn tolerant_json_extracts_trailing_commas_comments_newlines_unclosed_fence_bare_and_nested_fn() {
        let tools = sample_tools();

        // 1. Trailing commas + JS comments + URL inside string + raw newline inside string
        let messy_fenced = "```jsonc\n{\n  // call bash\n  \"tool_calls\": [\n    {\n      \"name\": \"bash\",\n      \"arguments\": {\n        \"command\": \"curl https://example.com/a\necho done\",\n      }, /* trailing comma */\n    },\n  ],\n}\n```";
        let (clean1, calls1) = extract_tool_calls_with_specs(messy_fenced, &tools, 60);
        assert!(clean1.is_empty());
        assert_eq!(calls1.len(), 1);
        assert_eq!(calls1[0].name, "bash");
        assert_eq!(
            calls1[0].arguments["command"],
            json!("curl https://example.com/a\necho done")
        );
        assert_eq!(calls1[0].arguments["timeout"], json!(60));

        // 2. Missing closing fence ```
        let unclosed_fence = "Let me check.\n```json\n{\"tool_calls\": [{\"name\": \"read\", \"arguments\": {\"path\": \"README.md\",}}]}";
        let (clean2, calls2) = extract_tool_calls_with_specs(unclosed_fence, &tools, 60);
        assert_eq!(clean2, "Let me check.");
        assert_eq!(calls2.len(), 1);
        assert_eq!(calls2[0].name, "read");
        assert_eq!(calls2[0].arguments["path"], json!("README.md"));

        // 3. Bare unfenced JSON + OpenAI nested function wrapper + trailing comma in stringified arguments
        let bare_nested = r#"Checking now. {"tool_calls": [{"id": "call_nested_1", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": \"dir\",}"}}]}"#;
        let (clean3, calls3) = extract_tool_calls_with_specs(bare_nested, &tools, 60);
        assert_eq!(clean3, "Checking now.");
        assert_eq!(calls3.len(), 1);
        assert_eq!(calls3[0].id, "call_nested_1");
        assert_eq!(calls3[0].name, "bash");
        assert_eq!(calls3[0].arguments["command"], json!("dir"));
        assert_eq!(calls3[0].arguments["timeout"], json!(60));
    }
}
