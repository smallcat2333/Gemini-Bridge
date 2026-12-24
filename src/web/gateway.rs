use crate::error::BridgeError;
use crate::protocol::now_unix_ts;
use crate::web::pool::{TurnRequest, WebPool, SUPPORTED_MODELS};
use crate::web::tool_bridge::{
    build_tool_bridge_instructions, extract_tool_calls, maybe_generate_local_title, ToolSpec,
};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::hash::{Hash, Hasher};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;
use tracing::info;
use uuid::Uuid;

const MAX_TRACE_ENTRIES: usize = 80;

#[derive(Debug, Clone, Serialize)]
pub struct TraceEntry {
    pub id: String,
    pub ts: u64,
    pub protocol: String,
    pub model: String,
    pub session_key: Option<String>,
    pub stream: bool,
    pub used_incremental: bool,
    pub tool_calls_count: usize,
    pub duration_ms: u64,
    pub status: String,
    pub error: Option<String>,
    pub input_preview: String,
    pub output_preview: String,
}

#[derive(Clone)]
pub struct GatewayState {
    pub pool: Arc<WebPool>,
    pub tool_bridge_enabled: bool,
    pub api_key: Option<String>,
    pub traces: Arc<Mutex<VecDeque<TraceEntry>>>,
}

impl GatewayState {
    pub fn new(pool: Arc<WebPool>, tool_bridge_enabled: bool, api_key: Option<String>) -> Self {
        Self {
            pool,
            tool_bridge_enabled,
            api_key,
            traces: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_TRACE_ENTRIES))),
        }
    }

    async fn push_trace(&self, entry: TraceEntry) {
        let mut guard = self.traces.lock().await;
        if guard.len() >= MAX_TRACE_ENTRIES {
            guard.pop_back();
        }
        guard.push_front(entry);
    }
}

pub async fn run_gateway_server(
    host: &str,
    port: u16,
    state: GatewayState,
) -> Result<(), BridgeError> {
    let app = Router::new()
        .route("/", get(console_page))
        .route("/health", get(health_handler))
        .route("/api/status", get(health_handler))
        .route("/api/sessions", get(list_sessions_handler))
        .route("/api/sessions/clear", post(clear_idle_tabs_handler))
        .route("/api/sessions/:key", delete(close_session_handler))
        .route("/api/traces", get(list_traces_handler).delete(clear_traces_handler))
        .route("/v1/models", get(list_models))
        .route("/models", get(list_models))
        .route("/v1/chat/completions", post(openai_chat_completions))
        .route("/chat/completions", post(openai_chat_completions))
        .route("/v1/messages", post(anthropic_messages))
        .route("/messages", post(anthropic_messages))
        .with_state(state);

    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| BridgeError::Other(anyhow::anyhow!("Invalid bind address: {e}")))?;

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| BridgeError::Other(anyhow::anyhow!("Failed to bind {addr}: {e}")))?;

    info!("Gemini Bridge local gateway listening on {addr}");
    axum::serve(listener, app)
        .await
        .map_err(|e| BridgeError::Other(anyhow::anyhow!("Gateway server error: {e}")))?;
    Ok(())
}

fn check_auth(headers: &HeaderMap, expected: Option<&str>) -> Result<(), Response> {
    let Some(secret) = expected.filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim);
    let x_api_key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim);

    if bearer == Some(secret) || x_api_key == Some(secret) {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "message": "Invalid API key" } })),
        )
            .into_response())
    }
}

async fn health_handler(State(state): State<GatewayState>) -> impl IntoResponse {
    let stats = state.pool.stats().await;
    Json(json!({
        "status": "ok",
        "tool_bridge": state.tool_bridge_enabled,
        "stats": stats,
        "models": SUPPORTED_MODELS.iter().map(|(id, desc)| json!({"id": id, "description": desc})).collect::<Vec<_>>(),
        "ts": now_unix_ts()
    }))
}

async fn list_sessions_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let sessions = state.pool.list_sessions().await;
    Json(json!({ "sessions": sessions, "ts": now_unix_ts() })).into_response()
}

async fn close_session_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let closed = state.pool.close_session(&key).await;
    Json(json!({ "closed": closed, "session_key": key })).into_response()
}

async fn clear_idle_tabs_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let closed = state.pool.clear_idle_tabs().await;
    Json(json!({ "closed_tabs": closed })).into_response()
}

async fn list_traces_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let traces: Vec<TraceEntry> = state.traces.lock().await.iter().cloned().collect();
    Json(json!({ "traces": traces, "ts": now_unix_ts() })).into_response()
}

async fn clear_traces_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    state.traces.lock().await.clear();
    Json(json!({ "cleared": true })).into_response()
}

async fn list_models(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let now = now_unix_ts();
    let data: Vec<Value> = SUPPORTED_MODELS
        .iter()
        .map(|(id, _)| {
            json!({
                "id": id,
                "object": "model",
                "created": now,
                "owned_by": "gemini-bridge"
            })
        })
        .collect();

    Json(json!({
        "object": "list",
        "data": data
    }))
    .into_response()
}

// ============================================================================
// OpenAI Compatible: POST /v1/chat/completions
// ============================================================================

#[derive(Debug, Deserialize)]
struct OpenAiChatRequest {
    #[serde(default = "default_model")]
    model: String,
    messages: Vec<OpenAiMessage>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiMessage {
    role: String,
    #[serde(default)]
    content: Value,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    tool_call_id: Option<String>,
}

fn default_model() -> String {
    "gemini-web-auto".to_string()
}

async fn openai_chat_completions(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(req): Json<OpenAiChatRequest>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }

    let system_text = req
        .messages
        .iter()
        .filter(|m| m.role == "system" || m.role == "developer")
        .map(|m| extract_text_content(&m.content))
        .collect::<Vec<_>>()
        .join("\n\n");

    let last_user_text = req
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(|m| extract_text_content(&m.content))
        .unwrap_or_default();

    // Fast-path local title generation without consuming Gemini Web quota.
    if let Some(local_title) = maybe_generate_local_title(&system_text, &last_user_text) {
        return build_openai_response(&req.model, req.stream, local_title, Vec::new());
    }

    let tool_specs = if state.tool_bridge_enabled {
        parse_openai_tools(&req.tools)
    } else {
        Vec::new()
    };

    let mut full_prompt = String::new();
    if !tool_specs.is_empty() {
        full_prompt.push_str(&build_tool_bridge_instructions(&tool_specs));
    }
    if !system_text.is_empty() {
        full_prompt.push_str(&format!("=== SYSTEM ===\n{system_text}\n=== END SYSTEM ===\n\n"));
    }
    for msg in &req.messages {
        if msg.role == "system" || msg.role == "developer" {
            continue;
        }
        full_prompt.push_str(&format_openai_message(msg));
    }

    let delta_prompt = req.messages.last().map(format_openai_message);
    let session_key = resolve_session_key(
        &headers,
        req.session_id.as_deref(),
        &system_text,
        req.messages
            .iter()
            .find(|m| m.role == "user")
            .map(|m| extract_text_content(&m.content))
            .as_deref(),
    );

    let started = Instant::now();
    let trace_session = session_key.clone();
    let turn_req = TurnRequest {
        session_key,
        model: req.model.clone(),
        thinking_level: req.reasoning_effort.clone(),
        full_prompt,
        delta_prompt,
        task_mode: None,
    };

    match state.pool.execute_turn(turn_req).await {
        Ok(resp) => {
            let (clean_text, calls) = if !tool_specs.is_empty() {
                extract_tool_calls(&resp.content)
            } else {
                (resp.content, Vec::new())
            };
            state
                .push_trace(TraceEntry {
                    id: format!("tr_{}", Uuid::new_v4().simple()),
                    ts: now_unix_ts(),
                    protocol: "openai".to_string(),
                    model: req.model.clone(),
                    session_key: trace_session,
                    stream: req.stream,
                    used_incremental: resp.used_incremental,
                    tool_calls_count: calls.len(),
                    duration_ms: resp.duration_ms,
                    status: "ok".to_string(),
                    error: None,
                    input_preview: preview_text(&last_user_text, 120),
                    output_preview: preview_text(&clean_text, 220),
                })
                .await;
            build_openai_response(&req.model, req.stream, clean_text, calls)
        }
        Err(err) => {
            state
                .push_trace(TraceEntry {
                    id: format!("tr_{}", Uuid::new_v4().simple()),
                    ts: now_unix_ts(),
                    protocol: "openai".to_string(),
                    model: req.model.clone(),
                    session_key: trace_session,
                    stream: req.stream,
                    used_incremental: false,
                    tool_calls_count: 0,
                    duration_ms: started.elapsed().as_millis() as u64,
                    status: "error".to_string(),
                    error: Some(err.to_string()),
                    input_preview: preview_text(&last_user_text, 120),
                    output_preview: String::new(),
                })
                .await;
            map_bridge_error_http(err)
        }
    }
}

fn build_openai_response(
    model: &str,
    stream_mode: bool,
    text: String,
    tool_calls: Vec<crate::web::tool_bridge::ParsedToolCall>,
) -> Response {
    let id = format!("chatcmpl-{}", Uuid::new_v4().simple());
    let created = now_unix_ts();
    let finish_reason = if tool_calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };

    let openai_calls: Vec<Value> = tool_calls
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            let args_str = serde_json::to_string(&c.arguments).unwrap_or_else(|_| "{}".into());
            json!({
                "index": idx,
                "id": c.id,
                "type": "function",
                "function": {
                    "name": c.name,
                    "arguments": args_str
                }
            })
        })
        .collect();

    if !stream_mode {
        let mut message = json!({
            "role": "assistant",
            "content": if text.is_empty() && !openai_calls.is_empty() { Value::Null } else { Value::String(text) }
        });
        if !openai_calls.is_empty() {
            message["tool_calls"] = Value::Array(openai_calls);
        }
        return Json(json!({
            "id": id,
            "object": "chat.completion",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "message": message,
                "finish_reason": finish_reason
            }]
        }))
        .into_response();
    }

    let mut events: Vec<Result<Event, Infallible>> = Vec::new();
    let mut delta = json!({ "role": "assistant" });
    if !text.is_empty() {
        delta["content"] = Value::String(text);
    }
    if !openai_calls.is_empty() {
        delta["tool_calls"] = Value::Array(openai_calls);
    }

    let chunk1 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": Value::Null
        }]
    });
    events.push(Ok(Event::default().data(chunk1.to_string())));

    let chunk2 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish_reason
        }]
    });
    events.push(Ok(Event::default().data(chunk2.to_string())));
    events.push(Ok(Event::default().data("[DONE]")));

    Sse::new(stream::iter(events))
        .keep_alive(KeepAlive::default())
        .into_response()
}

// ============================================================================
// Anthropic Compatible: POST /v1/messages (Claude Code friendly)
// ============================================================================

#[derive(Debug, Deserialize)]
struct AnthropicRequest {
    #[serde(default = "default_model")]
    model: String,
    #[serde(default)]
    system: Value,
    messages: Vec<AnthropicMessage>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    tools: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct AnthropicMessage {
    role: String,
    content: Value,
}

async fn anthropic_messages(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(req): Json<AnthropicRequest>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }

    let system_text = extract_text_content(&req.system);
    let last_user_text = req
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(|m| extract_text_content(&m.content))
        .unwrap_or_default();

    if let Some(local_title) = maybe_generate_local_title(&system_text, &last_user_text) {
        return build_anthropic_response(&req.model, req.stream, local_title, Vec::new());
    }

    let tool_specs = if state.tool_bridge_enabled {
        parse_anthropic_tools(&req.tools)
    } else {
        Vec::new()
    };

    let mut full_prompt = String::new();
    if !tool_specs.is_empty() {
        full_prompt.push_str(&build_tool_bridge_instructions(&tool_specs));
    }
    if !system_text.is_empty() {
        full_prompt.push_str(&format!("=== CONTEXT ===\n{system_text}\n=== END CONTEXT ===\n\n"));
    }
    for msg in &req.messages {
        full_prompt.push_str(&format_anthropic_message(msg));
    }

    let delta_prompt = req.messages.last().map(format_anthropic_message);
    let session_key = resolve_session_key(
        &headers,
        None,
        &system_text,
        req.messages
            .iter()
            .find(|m| m.role == "user")
            .map(|m| extract_text_content(&m.content))
            .as_deref(),
    );

    let started = Instant::now();
    let trace_session = session_key.clone();
    let turn_req = TurnRequest {
        session_key,
        model: req.model.clone(),
        thinking_level: None,
        full_prompt,
        delta_prompt,
        task_mode: None,
    };

    match state.pool.execute_turn(turn_req).await {
        Ok(resp) => {
            let (clean_text, calls) = if !tool_specs.is_empty() {
                extract_tool_calls(&resp.content)
            } else {
                (resp.content, Vec::new())
            };
            state
                .push_trace(TraceEntry {
                    id: format!("tr_{}", Uuid::new_v4().simple()),
                    ts: now_unix_ts(),
                    protocol: "anthropic".to_string(),
                    model: req.model.clone(),
                    session_key: trace_session,
                    stream: req.stream,
                    used_incremental: resp.used_incremental,
                    tool_calls_count: calls.len(),
                    duration_ms: resp.duration_ms,
                    status: "ok".to_string(),
                    error: None,
                    input_preview: preview_text(&last_user_text, 120),
                    output_preview: preview_text(&clean_text, 220),
                })
                .await;
            build_anthropic_response(&req.model, req.stream, clean_text, calls)
        }
        Err(err) => {
            state
                .push_trace(TraceEntry {
                    id: format!("tr_{}", Uuid::new_v4().simple()),
                    ts: now_unix_ts(),
                    protocol: "anthropic".to_string(),
                    model: req.model.clone(),
                    session_key: trace_session,
                    stream: req.stream,
                    used_incremental: false,
                    tool_calls_count: 0,
                    duration_ms: started.elapsed().as_millis() as u64,
                    status: "error".to_string(),
                    error: Some(err.to_string()),
                    input_preview: preview_text(&last_user_text, 120),
                    output_preview: String::new(),
                })
                .await;
            map_bridge_error_http(err)
        }
    }
}

fn build_anthropic_response(
    model: &str,
    stream_mode: bool,
    text: String,
    tool_calls: Vec<crate::web::tool_bridge::ParsedToolCall>,
) -> Response {
    let msg_id = format!("msg_{}", Uuid::new_v4().simple());
    let stop_reason = if tool_calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };

    let mut content_blocks: Vec<Value> = Vec::new();
    if !text.is_empty() || tool_calls.is_empty() {
        content_blocks.push(json!({ "type": "text", "text": text }));
    }
    for call in &tool_calls {
        content_blocks.push(json!({
            "type": "tool_use",
            "id": call.id,
            "name": call.name,
            "input": call.arguments
        }));
    }

    if !stream_mode {
        return Json(json!({
            "id": msg_id,
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": content_blocks,
            "stop_reason": stop_reason,
            "stop_sequence": Value::Null,
            "usage": { "input_tokens": 0, "output_tokens": 0 }
        }))
        .into_response();
    }

    let mut events: Vec<Result<Event, Infallible>> = Vec::new();
    events.push(Ok(Event::default().event("message_start").data(
        json!({
            "type": "message_start",
            "message": {
                "id": msg_id,
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "stop_reason": Value::Null,
                "stop_sequence": Value::Null,
                "usage": { "input_tokens": 0, "output_tokens": 0 }
            }
        })
        .to_string(),
    )));

    for (idx, block) in content_blocks.iter().enumerate() {
        let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("text");
        if block_type == "text" {
            let txt = block.get("text").and_then(|v| v.as_str()).unwrap_or("");
            events.push(Ok(Event::default().event("content_block_start").data(
                json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": { "type": "text", "text": "" }
                })
                .to_string(),
            )));
            events.push(Ok(Event::default().event("content_block_delta").data(
                json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": { "type": "text_delta", "text": txt }
                })
                .to_string(),
            )));
            events.push(Ok(Event::default().event("content_block_stop").data(
                json!({ "type": "content_block_stop", "index": idx }).to_string(),
            )));
        } else if block_type == "tool_use" {
            let id = block.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let name = block.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let input_json =
                serde_json::to_string(block.get("input").unwrap_or(&json!({}))).unwrap_or_else(|_| "{}".into());
            events.push(Ok(Event::default().event("content_block_start").data(
                json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": { "type": "tool_use", "id": id, "name": name, "input": {} }
                })
                .to_string(),
            )));
            events.push(Ok(Event::default().event("content_block_delta").data(
                json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": { "type": "input_json_delta", "partial_json": input_json }
                })
                .to_string(),
            )));
            events.push(Ok(Event::default().event("content_block_stop").data(
                json!({ "type": "content_block_stop", "index": idx }).to_string(),
            )));
        }
    }

    events.push(Ok(Event::default().event("message_delta").data(
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": stop_reason, "stop_sequence": Value::Null },
            "usage": { "output_tokens": 0 }
        })
        .to_string(),
    )));
    events.push(Ok(Event::default()
        .event("message_stop")
        .data(json!({ "type": "message_stop" }).to_string())));

    Sse::new(stream::iter(events))
        .keep_alive(KeepAlive::default())
        .into_response()
}

// ============================================================================
// Helpers & Embedded Status Console
// ============================================================================

fn parse_openai_tools(raw_tools: &[Value]) -> Vec<ToolSpec> {
    raw_tools
        .iter()
        .filter_map(|t| {
            let f = t.get("function").unwrap_or(t);
            let name = f.get("name")?.as_str()?.to_string();
            let description = f
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let parameters = f.get("parameters").cloned().unwrap_or_else(|| json!({}));
            Some(ToolSpec {
                name,
                description,
                parameters,
            })
        })
        .collect()
}

fn parse_anthropic_tools(raw_tools: &[Value]) -> Vec<ToolSpec> {
    raw_tools
        .iter()
        .filter_map(|t| {
            let name = t.get("name")?.as_str()?.to_string();
            let description = t
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let parameters = t.get("input_schema").cloned().unwrap_or_else(|| json!({}));
            Some(ToolSpec {
                name,
                description,
                parameters,
            })
        })
        .collect()
}

fn extract_text_content(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match kind {
                    "text" => item.get("text").and_then(|v| v.as_str()).map(String::from),
                    "tool_result" => {
                        let id = item.get("tool_use_id").and_then(|v| v.as_str()).unwrap_or("");
                        let inner = item
                            .get("content")
                            .map(extract_text_content)
                            .unwrap_or_default();
                        Some(format!("[Tool Result {id}]\n{inner}"))
                    }
                    "tool_use" => {
                        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let input = item.get("input").cloned().unwrap_or_else(|| json!({}));
                        Some(format!("[Assistant Tool Call {name}] {input}"))
                    }
                    _ => item.get("text").and_then(|v| v.as_str()).map(String::from),
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn format_openai_message(msg: &OpenAiMessage) -> String {
    let text = extract_text_content(&msg.content);
    match msg.role.as_str() {
        "tool" => format!(
            "[Tool Result {} ({})]\n{}\n\n",
            msg.name.as_deref().unwrap_or("tool"),
            msg.tool_call_id.as_deref().unwrap_or(""),
            text
        ),
        other => format!("[{}]\n{}\n\n", other.to_uppercase(), text),
    }
}

fn format_anthropic_message(msg: &AnthropicMessage) -> String {
    let text = extract_text_content(&msg.content);
    format!("[{}]\n{}\n\n", msg.role.to_uppercase(), text)
}

fn resolve_session_key(
    headers: &HeaderMap,
    explicit: Option<&str>,
    system_text: &str,
    first_user_text: Option<&str>,
) -> Option<String> {
    if let Some(s) = explicit.filter(|v| !v.trim().is_empty()) {
        return Some(s.to_string());
    }
    if let Some(h) = headers
        .get("x-session-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.trim().is_empty())
    {
        return Some(h.to_string());
    }
    // Derive a stable fingerprint from (system + first user message) so multi-turn
    // conversations from OpenAI/Anthropic clients automatically pin 1:1 to a Gemini Web tab.
    let first = first_user_text.filter(|v| !v.trim().is_empty())?;
    let mut hasher = DefaultHasher::new();
    system_text.hash(&mut hasher);
    first.hash(&mut hasher);
    Some(format!("fp_{:016x}", hasher.finish()))
}

fn map_bridge_error_http(err: BridgeError) -> Response {
    let status = match &err {
        BridgeError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
        BridgeError::DriverUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_GATEWAY,
    };
    (
        status,
        Json(json!({
            "error": {
                "code": err.error_code(),
                "message": err.to_string()
            }
        })),
    )
        .into_response()
}

fn preview_text(s: &str, max_chars: usize) -> String {
    let single = s.replace(['\r', '\n'], " ");
    let trimmed = single.trim();
    let mut out: String = trimmed.chars().take(max_chars).collect();
    if trimmed.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

async fn console_page() -> Html<&'static str> {
    Html(include_str!("console.html"))
}
