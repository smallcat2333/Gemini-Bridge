use crate::error::BridgeError;
use crate::protocol::now_unix_ts;
use crate::web::accounts::{AccountConfig, SchedulingStrategy};
use crate::web::magpie_usage::{
    estimate_tokens, infer_harness_from_headers, MagpieUsageRecord, MagpieUsageWriter,
};
use crate::web::multimodal::{
    decode_base64_strict, extract_anthropic_content, extract_openai_content,
    materialize_attachments, AttachmentBatch, MultimodalError, PendingAttachment,
    GATEWAY_BODY_LIMIT_BYTES, MAX_SINGLE_ATTACHMENT_BYTES,
};
use crate::web::permissions::{
    build_permission_prompt, is_clean_folder_item, parse_strict_folder_grant,
    validate_exact_command_text, PermissionAuditEntry, PermissionAuditFilter, PermissionDecision,
    PermissionKind, PermissionMode, PermissionRuleInput, TimeoutAction,
};
use crate::web::pi_config::{
    inspect_claude_code, inspect_pi_provider, install_claude_code, install_pi_provider,
};
use crate::web::pool::{
    TurnCancelHandle, TurnRequest, TurnStreamChannels, WebPool, SUPPORTED_MODELS,
};
use crate::web::tool_bridge::{
    build_tool_bridge_instructions_with_choice, decorate_delta_prompt_with_tool_choice,
    extract_tool_calls_with_choice, maybe_generate_local_title, parse_anthropic_tool_choice,
    parse_openai_tool_choice, validate_tool_choice_result, ParsedToolCall, ToolChoice,
    ToolChoiceDirective, ToolSpec, DEFAULT_FALLBACK_TOOL_TIMEOUT_SECS,
};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post, put};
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
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex};
use tracing::{info, warn};
use uuid::Uuid;

const MAX_TRACE_ENTRIES: usize = 80;
const MAX_TRACE_BODY_CHARS: usize = 8192;

#[derive(Debug, Clone, Serialize)]
pub struct TraceEntry {
    pub id: String,
    pub ts: u64,
    pub protocol: String,
    pub model: String,
    pub served_model: String,
    pub effort: Option<String>,
    pub account: String,
    pub tries: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub session_key: Option<String>,
    pub stream: bool,
    pub used_incremental: bool,
    pub used_standby_tab: bool,
    pub task_mode_active: bool,
    pub permission_mode: String,
    pub permissions_handled: Vec<PermissionAuditEntry>,
    pub tool_calls_count: usize,
    pub ttft_ms: Option<u64>,
    pub duration_ms: u64,
    pub status: String,
    pub error: Option<String>,
    pub input_preview: String,
    pub output_preview: String,
    pub full_input: String,
    pub full_output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay_body: Option<Value>,
    #[serde(default)]
    pub replay_truncated: bool,
}

#[derive(Clone)]
pub struct GatewayState {
    pub pool: Arc<WebPool>,
    pub magpie_usage: Arc<MagpieUsageWriter>,
    pub tool_bridge_enabled: bool,
    pub api_key: Option<String>,
    pub traces: Arc<Mutex<VecDeque<TraceEntry>>>,
}

impl GatewayState {
    pub fn new(
        pool: Arc<WebPool>,
        magpie_usage: Arc<MagpieUsageWriter>,
        tool_bridge_enabled: bool,
        api_key: Option<String>,
    ) -> Self {
        Self {
            pool,
            magpie_usage,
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

const SSE_DISCONNECT_GRACE_MS: u64 = 1400;
const SSE_KEEPALIVE_INTERVAL_SECS: u64 = 1;

fn is_protocol_cors_path(path: &str) -> bool {
    path == "/health"
        || path == "/models"
        || path == "/chat/completions"
        || path == "/messages"
        || path == "/messages/count_tokens"
        || path.starts_with("/v1/")
}

fn is_trusted_console_origin(origin: &str, host_header: Option<&str>) -> bool {
    let trimmed = origin.trim();
    if trimmed.eq_ignore_ascii_case("tauri://localhost")
        || trimmed.eq_ignore_ascii_case("http://tauri.localhost")
        || trimmed.eq_ignore_ascii_case("https://tauri.localhost")
    {
        return true;
    }
    if let Some(host) = host_header.map(str::trim).filter(|h| !h.is_empty()) {
        if trimmed.eq_ignore_ascii_case(&format!("http://{host}"))
            || trimmed.eq_ignore_ascii_case(&format!("https://{host}"))
        {
            return true;
        }
    }
    false
}

fn resolve_allow_headers(req_headers: &HeaderMap) -> HeaderValue {
    req_headers
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| HeaderValue::from_str(s).ok())
        .unwrap_or_else(|| {
            HeaderValue::from_static(
                "Authorization, Content-Type, x-api-key, Last-Event-ID, anthropic-version, anthropic-beta, x-session-id, x-session-affinity, x-gemini-mode, x-gemini-thinking, x-gemini-permission-mode, x-gemini-account, x-gemini-include-thoughts, x-thinking-level, x-reasoning-effort",
            )
        })
}

fn apply_protocol_cors_headers(resp: &mut Response, req_headers: &HeaderMap) {
    let headers = resp.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        resolve_allow_headers(req_headers),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("x-request-id, x-gemini-served-model, x-gemini-served-effort"),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("86400"),
    );
}

fn apply_trusted_console_cors_headers(
    resp: &mut Response,
    origin: &str,
    req_headers: &HeaderMap,
) {
    let headers = resp.headers_mut();
    if let Ok(origin_val) = HeaderValue::from_str(origin.trim()) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin_val);
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        resolve_allow_headers(req_headers),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("86400"),
    );
}

async fn cors_middleware(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let req_headers = req.headers().clone();

    if is_protocol_cors_path(&path) {
        if req.method() == Method::OPTIONS {
            let mut resp = StatusCode::NO_CONTENT.into_response();
            apply_protocol_cors_headers(&mut resp, &req_headers);
            return resp;
        }
        let mut resp = next.run(req).await;
        apply_protocol_cors_headers(&mut resp, &req_headers);
        return resp;
    }

    // Management console & /api/* endpoints: never expose wildcard CORS to arbitrary web origins.
    let origin = req_headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let host = req_headers.get(header::HOST).and_then(|v| v.to_str().ok());

    if let Some(orig) = origin {
        if !is_trusted_console_origin(orig, host) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": {
                        "code": "FORBIDDEN_ORIGIN",
                        "message": "Cross-origin access to local management API is forbidden"
                    }
                })),
            )
                .into_response();
        }
        if req.method() == Method::OPTIONS {
            let mut resp = StatusCode::NO_CONTENT.into_response();
            apply_trusted_console_cors_headers(&mut resp, orig, &req_headers);
            return resp;
        }
        let mut resp = next.run(req).await;
        apply_trusted_console_cors_headers(&mut resp, orig, &req_headers);
        return resp;
    }

    next.run(req).await
}

pub fn build_gateway_router(state: GatewayState) -> Router {
    Router::new()
        .route("/", get(console_page))
        .route("/health", get(public_health_handler))
        .route("/api/status", get(health_handler))
        .route("/api/browser/open", post(open_browser_handler))
        .route("/api/accounts", get(list_accounts_handler).post(upsert_account_handler))
        .route("/api/accounts/:id", delete(delete_account_handler))
        .route("/api/accounts/switch", post(switch_account_handler))
        .route("/api/accounts/discover", post(discover_accounts_handler))
        .route("/api/accounts/add-login", post(add_account_login_handler))
        .route("/api/accounts/reset-quota", post(reset_quota_handler))
        .route("/api/accounts/relay", post(set_relay_handler))
        .route(
            "/api/accounts/strategy",
            get(get_strategy_handler).post(set_strategy_handler),
        )
        .route("/api/quota", get(get_quota_handler))
        .route("/api/quota/check", post(check_quota_handler))
        .route(
            "/api/quota/patrol",
            get(get_quota_patrol_handler).post(set_quota_patrol_handler),
        )
        .route("/api/quota/patrol/run", post(run_quota_patrol_handler))
        .route("/api/quota/alerts/ack", post(ack_quota_alerts_handler))
        .route("/api/events", get(management_events_handler))
        .route("/api/permissions", get(list_permissions_handler))
        .route("/api/permissions/mode", post(set_permission_mode_handler))
        .route("/api/permissions/config", post(set_permission_config_handler))
        .route(
            "/api/permissions/rules",
            get(list_permission_rules_handler).post(create_permission_rule_handler),
        )
        .route(
            "/api/permissions/rules/:id",
            put(update_permission_rule_handler).delete(delete_permission_rule_handler),
        )
        .route(
            "/api/permissions/audit",
            get(list_permission_audit_handler).delete(clear_permission_audit_handler),
        )
        .route("/api/permissions/simulate", post(simulate_permission_handler))
        .route("/api/permissions/:id/decision", post(decide_permission_handler))
        .route("/api/thinking", post(set_thinking_level_handler))
        .route("/api/temp-chat", post(set_temp_chat_handler))
        .route("/api/pi/status", get(pi_status_handler))
        .route("/api/pi/install", post(pi_install_handler))
        .route("/api/clients/claude/status", get(claude_status_handler))
        .route("/api/clients/claude/install", post(claude_install_handler))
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
        .route("/v1/messages/count_tokens", post(anthropic_count_tokens))
        .route("/messages/count_tokens", post(anthropic_count_tokens))
        .layer(DefaultBodyLimit::max(GATEWAY_BODY_LIMIT_BYTES))
        .layer(middleware::from_fn(cors_middleware))
        .with_state(state)
}

pub async fn run_gateway_server(
    host: &str,
    port: u16,
    state: GatewayState,
) -> Result<(), BridgeError> {
    let app = build_gateway_router(state);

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

async fn public_health_handler() -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "ts": now_unix_ts()
    }))
}

async fn health_handler(State(state): State<GatewayState>) -> impl IntoResponse {
    let stats = state.pool.stats().await;
    let magpie_usage = state.magpie_usage.status();
    let pi_integration = inspect_pi_provider();
    let claude_integration = inspect_claude_code();
    let auth_required = state
        .api_key
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    Json(json!({
        "status": "ok",
        "auth_required": auth_required,
        "tool_bridge": state.tool_bridge_enabled,
        "stats": stats,
        "magpie_usage": magpie_usage,
        "pi_integration": pi_integration,
        "claude_integration": claude_integration,
        "models": SUPPORTED_MODELS.iter().map(|(id, desc)| json!({"id": id, "description": desc})).collect::<Vec<_>>(),
        "ts": now_unix_ts()
    }))
}

async fn open_browser_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    match state.pool.open_browser_window().await {
        Ok(url) => Json(json!({ "status": "ok", "url": url })).into_response(),
        Err(err) => map_bridge_error_http(err),
    }
}

// ============================================================================
// Multi-Account & Quota Management APIs
// ============================================================================

async fn list_accounts_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let mgr = state.pool.accounts_manager();
    let active = mgr.active_target();
    let accounts = mgr.list_snapshots();
    let patrol = state.pool.quota_patrol_status();
    let alerts = mgr.list_alerts();
    Json(json!({
        "accounts": accounts,
        "active_account_id": active.id,
        "active_account_display": active.display_name,
        "auto_relay": mgr.auto_relay_enabled(),
        "relay_count": mgr.relay_count(),
        "strategy": mgr.strategy(),
        "model_routes": mgr.model_routes(),
        "patrol": patrol,
        "alerts": alerts,
        "supported_models": SUPPORTED_MODELS.iter().map(|(id, desc)| json!({"id": id, "description": desc})).collect::<Vec<_>>(),
        "config_path": mgr.config_path(),
        "ts": now_unix_ts()
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct UpsertAccountBody {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    label: Option<String>,
    authuser: u32,
    #[serde(default)]
    app_url: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    plan_tier: Option<String>,
    #[serde(default = "default_true_bool")]
    enabled: bool,
    #[serde(default)]
    priority: Option<u32>,
}

fn default_true_bool() -> bool {
    true
}

async fn upsert_account_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<UpsertAccountBody>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let id = body
        .id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("u{}", body.authuser));
    let letter = (b'A' + (body.authuser.min(25) as u8)) as char;
    let label = body
        .label
        .filter(|s| !s.trim().is_empty())
        .or_else(|| body.email.clone().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| format!("账号 {letter} (u/{})", body.authuser));
    let cfg = AccountConfig {
        id,
        label,
        authuser: body.authuser,
        app_url: body.app_url.filter(|s| !s.trim().is_empty()),
        email: body.email.filter(|s| !s.trim().is_empty()),
        plan_tier: body.plan_tier.filter(|s| !s.trim().is_empty()),
        enabled: body.enabled,
        priority: body.priority.unwrap_or(body.authuser),
    };
    let snap = state.pool.accounts_manager().upsert_account(cfg);
    Json(json!({ "status": "ok", "account": snap })).into_response()
}

async fn delete_account_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    match state.pool.accounts_manager().remove_account(&id) {
        Ok(removed) => Json(json!({ "status": "ok", "removed": removed, "id": id })).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": err.to_string() } })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct SwitchAccountBody {
    account_id: String,
}

async fn switch_account_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<SwitchAccountBody>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    match state.pool.switch_account(&body.account_id).await {
        Ok(snap) => Json(json!({ "status": "ok", "account": snap })).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": err.to_string() } })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize, Default)]
struct DiscoverAccountsBody {
    #[serde(default)]
    max_slots: Option<u32>,
}

async fn discover_accounts_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Option<Json<DiscoverAccountsBody>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let max_slots = body.and_then(|b| b.0.max_slots).unwrap_or(4);
    let accounts = state.pool.discover_signed_in_accounts(max_slots).await;
    Json(json!({
        "status": "ok",
        "accounts": accounts,
        "ts": now_unix_ts()
    }))
    .into_response()
}

async fn add_account_login_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    match state.pool.open_add_account_login().await {
        Ok(url) => Json(json!({ "status": "ok", "url": url })).into_response(),
        Err(err) => map_bridge_error_http(err),
    }
}

#[derive(Debug, Deserialize, Default)]
struct ResetQuotaBody {
    #[serde(default)]
    account_id: Option<String>,
}

async fn reset_quota_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Option<Json<ResetQuotaBody>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let target = body.and_then(|b| b.0.account_id);
    let reset_count = state
        .pool
        .accounts_manager()
        .reset_quota(target.as_deref());
    Json(json!({
        "status": "ok",
        "reset_count": reset_count,
        "accounts": state.pool.accounts_manager().list_snapshots()
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct SetRelayBody {
    enabled: bool,
}

async fn set_relay_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<SetRelayBody>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    state.pool.accounts_manager().set_auto_relay(body.enabled);
    Json(json!({ "status": "ok", "auto_relay": body.enabled })).into_response()
}

#[derive(Debug, Deserialize)]
struct SetStrategyBody {
    strategy: String,
    #[serde(default)]
    auto_relay: Option<bool>,
    #[serde(default)]
    model_routes: Option<std::collections::HashMap<String, String>>,
}

async fn get_strategy_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let mgr = state.pool.accounts_manager();
    Json(json!({
        "status": "ok",
        "strategy": mgr.strategy(),
        "auto_relay": mgr.auto_relay_enabled(),
        "model_routes": mgr.model_routes(),
        "available_strategies": ["relay", "model_routing", "load_balance"],
        "supported_models": SUPPORTED_MODELS.iter().map(|(id, desc)| json!({"id": id, "description": desc})).collect::<Vec<_>>(),
        "ts": now_unix_ts()
    }))
    .into_response()
}

async fn set_strategy_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<SetStrategyBody>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let Some(parsed) = SchedulingStrategy::from_str_opt(&body.strategy) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "message": format!("不支持的调度策略 '{}'（可选 relay | model_routing | load_balance）", body.strategy)
                }
            })),
        )
            .into_response();
    };
    match state.pool.accounts_manager().update_scheduling(
        parsed,
        body.auto_relay,
        body.model_routes,
    ) {
        Ok((strategy, auto_relay, model_routes)) => Json(json!({
            "status": "ok",
            "strategy": strategy,
            "auto_relay": auto_relay,
            "model_routes": model_routes,
            "ts": now_unix_ts()
        }))
        .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": err.to_string() } })),
        )
            .into_response(),
    }
}

async fn get_quota_patrol_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let mgr = state.pool.accounts_manager();
    Json(json!({
        "status": "ok",
        "patrol": state.pool.quota_patrol_status(),
        "alerts": mgr.list_alerts(),
        "ts": now_unix_ts()
    }))
    .into_response()
}

#[derive(Debug, Deserialize, Default)]
struct SetQuotaPatrolBody {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    interval_secs: Option<u64>,
    #[serde(default)]
    only_when_idle: Option<bool>,
}

async fn set_quota_patrol_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<SetQuotaPatrolBody>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    match state.pool.update_quota_patrol_config(
        body.enabled,
        body.interval_secs,
        body.only_when_idle,
    ) {
        Ok(patrol) => Json(json!({
            "status": "ok",
            "patrol": patrol,
            "ts": now_unix_ts()
        }))
        .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": err.to_string() } })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize, Default)]
struct RunQuotaPatrolBody {
    #[serde(default)]
    force: bool,
}

async fn run_quota_patrol_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Option<Json<RunQuotaPatrolBody>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let force = body.map(|b| b.0.force).unwrap_or(false);
    let summary = state.pool.run_quota_patrol_once(force).await;
    let mgr = state.pool.accounts_manager();
    Json(json!({
        "status": "ok",
        "outcome": summary.outcome,
        "checked_accounts": summary.checked_accounts,
        "reused_tabs": summary.reused_tabs,
        "skipped_accounts": summary.skipped_accounts,
        "reports": summary.reports,
        "patrol": state.pool.quota_patrol_status(),
        "alerts": mgr.list_alerts(),
        "accounts": mgr.list_snapshots(),
        "ts": now_unix_ts()
    }))
    .into_response()
}

#[derive(Debug, Deserialize, Default)]
struct AckQuotaAlertsBody {
    #[serde(default)]
    alert_id: Option<String>,
}

async fn ack_quota_alerts_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Option<Json<AckQuotaAlertsBody>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let target = body
        .and_then(|b| b.0.alert_id)
        .filter(|s| !s.trim().is_empty());
    let mgr = state.pool.accounts_manager();
    let acknowledged_count = mgr.ack_alerts(target.as_deref());
    Json(json!({
        "status": "ok",
        "acknowledged_count": acknowledged_count,
        "patrol": state.pool.quota_patrol_status(),
        "alerts": mgr.list_alerts(),
        "ts": now_unix_ts()
    }))
    .into_response()
}

async fn get_quota_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let mgr = state.pool.accounts_manager();
    Json(json!({
        "status": "ok",
        "active_account_id": mgr.active_target().id,
        "auto_relay": mgr.auto_relay_enabled(),
        "relay_count": mgr.relay_count(),
        "strategy": mgr.strategy(),
        "model_routes": mgr.model_routes(),
        "patrol": state.pool.quota_patrol_status(),
        "alerts": mgr.list_alerts(),
        "accounts": mgr.list_snapshots(),
        "ts": now_unix_ts()
    }))
    .into_response()
}

#[derive(Debug, Deserialize, Default)]
struct CheckQuotaBody {
    #[serde(default)]
    account_id: Option<String>,
}

async fn check_quota_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Option<Json<CheckQuotaBody>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let target = body
        .and_then(|b| b.0.account_id)
        .filter(|s| !s.trim().is_empty());
    if let Some(acc_id) = target {
        match state.pool.probe_account_quota(&acc_id).await {
            Ok(report) => Json(json!({
                "status": "ok",
                "reports": [report],
                "patrol": state.pool.quota_patrol_status(),
                "alerts": state.pool.accounts_manager().list_alerts(),
                "accounts": state.pool.accounts_manager().list_snapshots(),
                "ts": now_unix_ts()
            }))
            .into_response(),
            Err(err) => map_bridge_error_http(err),
        }
    } else {
        let reports = state.pool.probe_all_accounts_quota().await;
        Json(json!({
            "status": "ok",
            "reports": reports,
            "patrol": state.pool.quota_patrol_status(),
            "alerts": state.pool.accounts_manager().list_alerts(),
            "accounts": state.pool.accounts_manager().list_snapshots(),
            "ts": now_unix_ts()
        }))
        .into_response()
    }
}

async fn list_permissions_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let broker = state.pool.permission_broker();
    let last_event_id = broker.current_event_seq();
    let pending = broker.list_pending().await;
    let audit = broker.list_audit().await;
    let rules = broker.list_rules_sync();
    let audit_total = audit.len();
    Json(json!({
        "ok": true,
        "status": "ok",
        "permission_mode": broker.current_mode().as_str(),
        "project_timeout_secs": broker.project_timeout_secs(),
        "timeout_action": broker.timeout_action().as_str(),
        "auto_approved_total": broker.auto_approved_total.load(std::sync::atomic::Ordering::Relaxed),
        "auto_skipped_total": broker.auto_skipped_total.load(std::sync::atomic::Ordering::Relaxed),
        "pending": pending,
        "audit": audit,
        "audit_total": audit_total,
        "rules": rules,
        "last_event_id": last_event_id,
        "ts": now_unix_ts()
    }))
    .into_response()
}

async fn management_events_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }

    // Reconnect clients may send Last-Event-ID; we immediately deliver an authoritative
    // full `snapshot` captured AFTER subscribing to the broadcast channel so no pending
    // item can be dropped between snapshot and live stream, and resolved items are never
    // resurrected by replaying stale historical events after the snapshot.
    let _last_event_id_header = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());

    let broker = Arc::clone(state.pool.permission_broker());
    let (snapshot_seq, snapshot_payload, rx) = broker.subscribe_with_snapshot();

    let mut initial: VecDeque<Event> = VecDeque::new();
    let mut snap_event = Event::default()
        .retry(Duration::from_secs(3))
        .event("snapshot")
        .data(snapshot_payload.to_string());
    if snapshot_seq > 0 {
        snap_event = snap_event.id(snapshot_seq.to_string());
    }
    initial.push_back(snap_event);

    struct MgmtSseState {
        broker: Arc<crate::web::permissions::PermissionBroker>,
        rx: tokio::sync::broadcast::Receiver<crate::web::permissions::ManagementEvent>,
        initial: VecDeque<Event>,
        last_seq: u64,
    }

    let sse_stream = stream::unfold(
        MgmtSseState {
            broker,
            rx,
            initial,
            last_seq: snapshot_seq,
        },
        |mut st| async move {
            if let Some(ev) = st.initial.pop_front() {
                return Some((Ok::<Event, Infallible>(ev), st));
            }
            loop {
                match st.rx.recv().await {
                    Ok(ev) => {
                        if ev.seq <= st.last_seq {
                            continue;
                        }
                        st.last_seq = ev.seq;
                        let sse_ev = Event::default()
                            .id(ev.seq.to_string())
                            .event(ev.event)
                            .data(ev.data.to_string());
                        return Some((Ok::<Event, Infallible>(sse_ev), st));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        let (new_seq, mut snap, new_rx) = st.broker.subscribe_with_snapshot();
                        if let Some(obj) = snap.as_object_mut() {
                            obj.insert("lagged_skipped".to_string(), json!(skipped));
                        }
                        st.rx = new_rx;
                        st.last_seq = st.last_seq.max(new_seq);
                        let mut sse_ev = Event::default().event("snapshot").data(snap.to_string());
                        if st.last_seq > 0 {
                            sse_ev = sse_ev.id(st.last_seq.to_string());
                        }
                        return Some((Ok::<Event, Infallible>(sse_ev), st));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    );

    let mut resp = Sse::new(sse_stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keepalive"),
        )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp
}

#[derive(Debug, Deserialize)]
struct SetPermissionConfigBody {
    #[serde(default)]
    project_timeout_secs: Option<u64>,
    #[serde(default)]
    timeout_action: Option<String>,
}

async fn set_permission_config_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<SetPermissionConfigBody>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let parsed_action = match body.timeout_action.as_deref() {
        None => None,
        Some(raw) => match TimeoutAction::parse_str(raw) {
            Some(act) => Some(act),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": { "message": format!("Unsupported timeout_action '{}' (expected skip | block)", raw) } })),
                )
                    .into_response();
            }
        },
    };
    match state
        .pool
        .permission_broker()
        .set_project_config(body.project_timeout_secs, parsed_action)
    {
        Ok((secs, act)) => Json(json!({
            "ok": true,
            "status": "ok",
            "project_timeout_secs": secs,
            "timeout_action": act.as_str(),
            "ts": now_unix_ts()
        }))
        .into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": msg } })),
        )
            .into_response(),
    }
}

async fn list_permission_rules_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let rules = state.pool.permission_broker().list_rules_sync();
    let total = rules.len();
    Json(json!({
        "ok": true,
        "status": "ok",
        "total": total,
        "rules": rules,
        "ts": now_unix_ts()
    }))
    .into_response()
}

async fn create_permission_rule_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<PermissionRuleInput>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    match state.pool.permission_broker().create_rule(body).await {
        Ok(rule) => (
            StatusCode::CREATED,
            Json(json!({
                "ok": true,
                "status": "ok",
                "rule": rule,
                "ts": now_unix_ts()
            })),
        )
            .into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": msg } })),
        )
            .into_response(),
    }
}

async fn update_permission_rule_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<PermissionRuleInput>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    match state.pool.permission_broker().update_rule(&id, body).await {
        Ok(Some(rule)) => Json(json!({
            "ok": true,
            "status": "ok",
            "rule": rule,
            "ts": now_unix_ts()
        }))
        .into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "message": format!("Permission rule '{}' not found", id) } })),
        )
            .into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": msg } })),
        )
            .into_response(),
    }
}

async fn delete_permission_rule_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    match state.pool.permission_broker().delete_rule(&id).await {
        Ok(true) => Json(json!({
            "ok": true,
            "status": "ok",
            "id": id,
            "ts": now_unix_ts()
        }))
        .into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "message": format!("Permission rule '{}' not found", id) } })),
        )
            .into_response(),
        Err(msg) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": { "message": msg } })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize, Default)]
struct AuditQueryParams {
    #[serde(default)]
    decision: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn list_permission_audit_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<AuditQueryParams>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let filter = PermissionAuditFilter {
        decision: query.decision,
        kind: query.kind,
        source: query.source,
        mode: query.mode,
        query: query.q,
        limit: query.limit,
    };
    let (total, filtered, items) = state.pool.permission_broker().query_audit(&filter);
    Json(json!({
        "ok": true,
        "status": "ok",
        "total": total,
        "filtered": filtered,
        "items": items,
        "ts": now_unix_ts()
    }))
    .into_response()
}

async fn clear_permission_audit_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    match state.pool.permission_broker().clear_audit().await {
        Ok(()) => Json(json!({
            "ok": true,
            "status": "ok",
            "ts": now_unix_ts()
        }))
        .into_response(),
        Err(msg) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "ok": false,
                "error": { "message": msg }
            })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize, Default)]
struct SimulatePermissionBody {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    targets: Option<Vec<String>>,
    #[serde(default)]
    session_key: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

async fn simulate_permission_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<SimulatePermissionBody>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let broker = Arc::clone(state.pool.permission_broker());
    let mode = broker.current_mode();
    let requested_kind = body
        .kind
        .as_deref()
        .and_then(PermissionKind::parse_str);

    let title = body.title.unwrap_or_else(|| match requested_kind {
        Some(PermissionKind::RunCommand) => "命令执行确认".to_string(),
        Some(PermissionKind::WorkspaceAction) => "工作区操作确认".to_string(),
        _ => "关联文件夹".to_string(),
    });
    let summary = body.summary.unwrap_or_else(|| match requested_kind {
        Some(PermissionKind::RunCommand) => {
            "运行本地命令：cargo check --all-targets".to_string()
        }
        Some(PermissionKind::WorkspaceAction) => {
            "向外部联系人发送工作区摘要邮件".to_string()
        }
        _ => "允许访问以下文件夹： • E:\\Project\\GitHub\\smallcat\\gemini-bridge".to_string(),
    });

    let mut prompt = build_permission_prompt(
        0,
        body.session_key.or_else(|| Some("sim-console".to_string())),
        "simulated-tab",
        title,
        summary,
        "允许".to_string(),
        "跳过".to_string(),
    );
    if let Some(k) = requested_kind {
        prompt.kind = k;
    }
    if let Some(explicit_targets) = body.targets {
        if explicit_targets
            .iter()
            .any(|t| t.chars().any(|c| c == '\0' || (c as u32) < 0x20))
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "message": "模拟目标路径包含非法控制字符" } })),
            )
                .into_response();
        }
        prompt.targets = explicit_targets;
    }
    prompt.simulated = true;
    prompt.command_context_verified = true;
    if let Some(secs) = body.timeout_secs {
        prompt.timeout_secs = secs;
    }

    let needs_suspend = mode == PermissionMode::Project
        && match broker.evaluate_rules(&prompt) {
            Some(r) => r.action == crate::web::permissions::PermissionRuleAction::Ask,
            None => true,
        };

    if needs_suspend {
        let prompt_id = prompt.id.clone();
        let wait_secs = if prompt.timeout_secs > 0 {
            prompt.timeout_secs.clamp(
                crate::web::permissions::MIN_PROJECT_TIMEOUT_SECS,
                crate::web::permissions::MAX_PROJECT_TIMEOUT_SECS,
            )
        } else {
            broker.project_timeout_secs()
        };
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        let broker_bg = Arc::clone(&broker);
        let prompt_bg = prompt.clone();
        tokio::spawn(async move {
            match broker_bg
                .resolve_detailed(PermissionMode::Project, prompt_bg.clone(), deadline)
                .await
            {
                Ok(res) => {
                    let audit = PermissionAuditEntry {
                        id: prompt_bg.id.clone(),
                        ts: now_unix_ts(),
                        session_key: prompt_bg.session_key.clone(),
                        mode: PermissionMode::Project.as_str().to_string(),
                        decision: res.decision.as_str().to_string(),
                        kind: prompt_bg.kind.as_str().to_string(),
                        title: prompt_bg.title.clone(),
                        summary: prompt_bg.summary.clone(),
                        targets: prompt_bg.targets.clone(),
                        click_method: "simulated".to_string(),
                        decision_source: res.decision_source,
                        reason: res.reason,
                        matched_rule_id: res.matched_rule_id,
                        matched_rule_name: res.matched_rule_name,
                        duration_ms: Some(res.duration_ms),
                    };
                    broker_bg.record_audit(audit).await;
                }
                Err(_) => {}
            }
        });

        let mut live_prompt = None;
        for _ in 0..40 {
            if let Some(p) = broker.get_pending_prompt(&prompt_id) {
                live_prompt = Some(p);
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        return Json(json!({
            "ok": true,
            "status": "ok",
            "pending": true,
            "prompt": live_prompt.unwrap_or(prompt),
            "ts": now_unix_ts()
        }))
        .into_response();
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    match broker.resolve_detailed(mode, prompt.clone(), deadline).await {
        Ok(res) => {
            let audit = PermissionAuditEntry {
                id: prompt.id.clone(),
                ts: now_unix_ts(),
                session_key: prompt.session_key.clone(),
                mode: mode.as_str().to_string(),
                decision: res.decision.as_str().to_string(),
                kind: prompt.kind.as_str().to_string(),
                title: prompt.title.clone(),
                summary: prompt.summary.clone(),
                targets: prompt.targets.clone(),
                click_method: "simulated".to_string(),
                decision_source: res.decision_source.clone(),
                reason: res.reason.clone(),
                matched_rule_id: res.matched_rule_id.clone(),
                matched_rule_name: res.matched_rule_name.clone(),
                duration_ms: Some(res.duration_ms),
            };
            broker.record_audit(audit.clone()).await;
            Json(json!({
                "ok": true,
                "status": "ok",
                "pending": false,
                "decision": res.decision.as_str(),
                "decision_source": res.decision_source,
                "reason": res.reason,
                "matched_rule_id": res.matched_rule_id,
                "audit": audit,
                "ts": now_unix_ts()
            }))
            .into_response()
        }
        Err(BridgeError::Blocked { reason, detail }) => (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "error": { "code": "BLOCKED", "reason": reason, "message": detail }
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": { "message": err.to_string() } })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct SetPermissionModeBody {
    mode: String,
}

async fn set_permission_mode_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<SetPermissionModeBody>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let Some(parsed) = PermissionMode::parse_str(&body.mode) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": format!("Unsupported permission mode '{}' (expected bypass | deny | fail_fast | project)", body.mode) } })),
        )
            .into_response();
    };
    state.pool.permission_broker().set_mode(parsed);
    Json(json!({
        "status": "ok",
        "permission_mode": parsed.as_str(),
        "ts": now_unix_ts()
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct SetThinkingLevelBody {
    thinking: Option<String>,
}

async fn set_thinking_level_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<SetThinkingLevelBody>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    match state.pool.set_default_thinking_level(body.thinking.as_deref()) {
        Ok(applied) => Json(json!({
            "status": "ok",
            "default_thinking_level": applied,
            "effective": applied.as_deref().unwrap_or("auto"),
            "ts": now_unix_ts()
        }))
        .into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": msg } })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct SetTempChatBody {
    enabled: bool,
}

async fn set_temp_chat_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<SetTempChatBody>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let applied = state.pool.set_temporary_chat(body.enabled);
    Json(json!({
        "status": "ok",
        "temporary_chat": applied,
        "ts": now_unix_ts()
    }))
    .into_response()
}

async fn pi_status_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    Json(json!({
        "ok": true,
        "status": "ok",
        "pi": inspect_pi_provider(),
        "ts": now_unix_ts()
    }))
    .into_response()
}

#[derive(Debug, Deserialize, Default)]
struct PiInstallBody {
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<u16>,
}

fn resolve_host_and_port(
    headers: &HeaderMap,
    req_host: Option<String>,
    req_port: Option<u16>,
) -> (String, u16) {
    let (hdr_host, hdr_port) = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.rsplit_once(':'))
        .map(|(h, p)| (Some(h.trim().to_string()), p.trim().parse::<u16>().ok()))
        .unwrap_or((None, None));
    let host = req_host
        .filter(|s| !s.trim().is_empty())
        .or(hdr_host)
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let port = req_port.or(hdr_port).unwrap_or(14328);
    (host, port)
}

async fn pi_install_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Option<Json<PiInstallBody>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let payload = body.map(|b| b.0).unwrap_or_default();
    let (host, port) = resolve_host_and_port(&headers, payload.host, payload.port);
    match install_pi_provider(&host, port, state.api_key.as_deref()) {
        Ok(pi) => Json(json!({
            "ok": true,
            "status": "ok",
            "pi": pi,
            "ts": now_unix_ts()
        }))
        .into_response(),
        Err(msg) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": { "message": msg } })),
        )
            .into_response(),
    }
}

async fn claude_status_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    Json(json!({
        "ok": true,
        "status": "ok",
        "claude": inspect_claude_code(),
        "ts": now_unix_ts()
    }))
    .into_response()
}

#[derive(Debug, Deserialize, Default)]
struct ClaudeInstallBody {
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    model: Option<String>,
}

async fn claude_install_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Option<Json<ClaudeInstallBody>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let payload = body.map(|b| b.0).unwrap_or_default();
    let (host, port) = resolve_host_and_port(&headers, payload.host, payload.port);
    match install_claude_code(&host, port, state.api_key.as_deref(), payload.model.as_deref()) {
        Ok(claude) => Json(json!({
            "ok": true,
            "status": "ok",
            "claude": claude,
            "ts": now_unix_ts()
        }))
        .into_response(),
        Err(msg) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": { "message": msg } })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct SaveRuleOption {
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    priority: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct DecidePermissionBody {
    decision: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    save_rule: Option<SaveRuleOption>,
}

async fn decide_permission_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<DecidePermissionBody>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let Some(dec) = PermissionDecision::parse_str(&body.decision) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": format!("Invalid decision '{}' (expected allow | skip)", body.decision) } })),
        )
            .into_response();
    };
    let broker = state.pool.permission_broker();
    let resolved_prompt = broker
        .submit_projected_decision_with_reason(&id, dec, body.reason.clone())
        .await;
    let Some(prompt) = resolved_prompt else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "message": format!("Pending permission '{}' not found or already resolved", id) } })),
        )
            .into_response();
    };

    let mut saved_rule = None;
    let mut rule_error = None;
    if let Some(opt) = body.save_rule {
        let default_scope = match prompt.kind {
            PermissionKind::ConnectFolders if !prompt.targets.is_empty() => "dir",
            _ => "command",
        };
        let scope = opt
            .scope
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_scope)
            .to_ascii_lowercase();
        let exact_summary_res: Result<String, String> = if !prompt.command_context_verified {
            let reason_msg = if prompt.kind == PermissionKind::RunCommand {
                "当前网页命令审批卡片缺少可确认的完整命令与工作目录上下文，拒绝自动沉淀规则，请继续人工审批"
            } else {
                "当前网页审批卡片缺少可确认的结构化操作上下文，拒绝自动沉淀规则，请继续人工审批或在规则表中手工配置"
            };
            Err(reason_msg.to_string())
        } else {
            validate_exact_command_text(&prompt.summary)
        };
        let rule_cond: Result<(Option<String>, Option<String>, bool), String> = match scope.as_str()
        {
            "dir" | "directory" | "path" => {
                let first_target = prompt.targets.first().cloned().filter(|s| !s.trim().is_empty());
                if prompt.kind == PermissionKind::RunCommand {
                    if dec == PermissionDecision::Allow && prompt.targets.len() > 1 {
                        Err("多目录命令审批无法自动沉淀单目录放行规则，请沿用人工审批或手工配置规则".to_string())
                    } else {
                        // Never broaden a command approval into a directory-only or substring rule.
                        exact_summary_res.map(|cmd| (first_target, Some(cmd), true))
                    }
                } else if prompt.kind != PermissionKind::ConnectFolders
                    || parse_strict_folder_grant(&prompt.title, &prompt.summary).is_none()
                    || prompt.targets.iter().any(|t| !is_clean_folder_item(t))
                {
                    Err("当前审批请求并非明确的纯文件夹授权结构，拒绝沉淀为目录规则，请继续人工审批".to_string())
                } else if !prompt.command_context_verified && !prompt.summary.contains('•') {
                    Err("当前网页审批卡片缺少结构化文件夹清单，无法可靠沉淀目录规则，请继续人工审批".to_string())
                } else if let Some(dir) = first_target {
                    if dec == PermissionDecision::Allow && prompt.targets.len() > 1 {
                        Err("多目录组合审批无法自动沉淀单目录放行规则，请在规则表中按需配置".to_string())
                    } else {
                        Ok((Some(dir), None, false))
                    }
                } else {
                    Err("当前审批请求缺少有效目录路径，无法沉淀目录规则".to_string())
                }
            }
            "command" | "summary" => {
                if prompt.kind == PermissionKind::RunCommand
                    && dec == PermissionDecision::Allow
                    && prompt.targets.len() > 1
                {
                    Err("多目录命令审批无法自动沉淀放行规则，请沿用人工审批".to_string())
                } else {
                    exact_summary_res.map(|cmd| {
                        let bound_dir = if prompt.kind == PermissionKind::RunCommand
                            && prompt.targets.len() == 1
                        {
                            prompt.targets.first().cloned()
                        } else {
                            None
                        };
                        (bound_dir, Some(cmd), true)
                    })
                }
            }
            other => Err(format!(
                "不支持的规则沉淀范围 '{}'（仅支持 dir | command）",
                other
            )),
        };

        match rule_cond {
            Ok((path_prefix, command_pattern, exact_command))
                if path_prefix.is_some() || command_pattern.is_some() =>
            {
                let input = PermissionRuleInput {
                    id: None,
                    name: opt.name,
                    enabled: Some(true),
                    priority: opt.priority.or(Some(50)),
                    kind: Some(prompt.kind.as_str().to_string()),
                    path_prefix,
                    command_pattern,
                    exact_command: Some(exact_command),
                    action: dec.as_str().to_string(),
                    reason: body
                        .reason
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| Some("由人工审批卡片快捷沉淀".to_string())),
                };
                match broker.create_rule(input).await {
                    Ok(rule) => saved_rule = Some(rule),
                    Err(err) => rule_error = Some(err),
                }
            }
            Ok(_) => {
                rule_error = Some("拒绝沉淀缺少明确目录或关键词条件的宽泛规则".to_string());
            }
            Err(err) => {
                rule_error = Some(err);
            }
        }
    }

    Json(json!({
        "ok": true,
        "status": "ok",
        "id": id,
        "decision": dec.as_str(),
        "saved_rule": saved_rule,
        "rule_error": rule_error
    }))
    .into_response()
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

#[derive(Debug, Deserialize, Default)]
struct TraceFilterQuery {
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    q: Option<String>,
}

fn filter_traces<'a>(
    entries: impl IntoIterator<Item = &'a TraceEntry>,
    filter: &TraceFilterQuery,
) -> Vec<TraceEntry> {
    let proto = filter
        .protocol
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        .map(str::to_ascii_lowercase);
    let status = filter
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        .map(str::to_ascii_lowercase);
    let model = filter
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        .map(str::to_ascii_lowercase);
    let q = filter
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);

    entries
        .into_iter()
        .filter(|t| {
            if let Some(p) = &proto {
                if t.protocol.to_ascii_lowercase() != *p {
                    return false;
                }
            }
            if let Some(st) = &status {
                if t.status.to_ascii_lowercase() != *st {
                    return false;
                }
            }
            if let Some(m) = &model {
                let req_m = t.model.to_ascii_lowercase();
                let srv_m = t.served_model.to_ascii_lowercase();
                if req_m != *m && srv_m != *m {
                    return false;
                }
            }
            if let Some(needle) = &q {
                let hit = t.input_preview.to_lowercase().contains(needle)
                    || t.output_preview.to_lowercase().contains(needle)
                    || t.full_input.to_lowercase().contains(needle)
                    || t.full_output.to_lowercase().contains(needle)
                    || t.model.to_lowercase().contains(needle)
                    || t.served_model.to_lowercase().contains(needle)
                    || t.account.to_lowercase().contains(needle)
                    || t.session_key
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(needle))
                    || t.error
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(needle));
                if !hit {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect()
}

async fn list_traces_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(filter): Query<TraceFilterQuery>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    let guard = state.traces.lock().await;
    let total = guard.len();
    let traces = filter_traces(guard.iter(), &filter);
    Json(json!({ "traces": traces, "total": total, "ts": now_unix_ts() })).into_response()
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
// Shared Incremental Turn Stream Pipeline
// ============================================================================

#[derive(Debug)]
enum TurnStreamItem {
    Meta {
        served_model: String,
        served_effort: Option<String>,
    },
    ThoughtDelta(String),
    TextDelta(String),
    Completed {
        served_model: String,
        served_effort: Option<String>,
        remaining_thoughts: String,
        remaining_text: String,
        tool_calls: Vec<ParsedToolCall>,
        input_tokens: u64,
        output_tokens: u64,
    },
}

fn attach_served_headers(
    mut resp: Response,
    response_id: &str,
    served_model: &str,
    served_effort: Option<&str>,
) -> Response {
    let headers = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(response_id) {
        headers.insert("x-request-id", v);
    }
    if let Ok(v) = HeaderValue::from_str(served_model) {
        headers.insert("x-gemini-served-model", v);
    }
    if let Some(eff) = served_effort.filter(|s| !s.is_empty()) {
        if let Ok(v) = HeaderValue::from_str(eff) {
            headers.insert("x-gemini-served-effort", v);
        }
    }
    resp
}

fn error_http_status_code(err: &BridgeError) -> u16 {
    match err {
        BridgeError::QuotaExhausted { .. } | BridgeError::Blocked { .. } => 429,
        BridgeError::Timeout(_) => 504,
        BridgeError::Cancelled(_) => 499,
        BridgeError::DriverUnavailable(_) => 503,
        BridgeError::LoginRequired(_) => 403,
        _ => 502,
    }
}

fn redact_data_url_base64(s: &str) -> Option<String> {
    let prefix_len = s.len().min(128);
    let mut end = prefix_len;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let lower_prefix = s[..end].to_ascii_lowercase();
    if lower_prefix.starts_with("data:") {
        if let Some(idx) = lower_prefix.find(";base64,") {
            let header = &s[..idx + ";base64,".len()];
            return Some(format!("{header}[redacted]"));
        }
    }
    None
}

fn cap_json_value_tracked(v: &Value, max_str_chars: usize) -> (Value, bool) {
    match v {
        Value::String(s) => {
            if let Some(redacted) = redact_data_url_base64(s) {
                (Value::String(redacted), true)
            } else if s.chars().count() > max_str_chars {
                (Value::String(cap_text(s, max_str_chars)), true)
            } else {
                (Value::String(s.clone()), false)
            }
        }
        Value::Array(arr) => {
            let mut truncated = false;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let (val, t) = cap_json_value_tracked(item, max_str_chars);
                truncated |= t;
                out.push(val);
            }
            (Value::Array(out), truncated)
        }
        Value::Object(map) => {
            let is_b64_source = map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("base64"));
            let mut truncated = false;
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, val) in map {
                if is_b64_source && k == "data" && val.is_string() {
                    truncated = true;
                    out.insert(k.clone(), Value::String("[base64 redacted]".to_string()));
                    continue;
                }
                if k == "file_data" && val.as_str().is_some_and(|s| !s.is_empty()) {
                    truncated = true;
                    out.insert(k.clone(), Value::String("[file_data redacted]".to_string()));
                    continue;
                }
                let (v_capped, t) = cap_json_value_tracked(val, max_str_chars);
                truncated |= t;
                out.insert(k.clone(), v_capped);
            }
            (Value::Object(out), truncated)
        }
        other => (other.clone(), false),
    }
}

fn build_openai_replay_body(
    req: &OpenAiChatRequest,
    resolved_thinking: Option<&str>,
    task_mode: Option<bool>,
    permission_mode: Option<PermissionMode>,
    account_id: Option<&str>,
) -> (Value, bool) {
    let mut truncated = false;
    let msgs: Vec<Value> = req
        .messages
        .iter()
        .map(|m| {
            let mut obj = serde_json::Map::new();
            obj.insert("role".to_string(), Value::String(m.role.clone()));
            let (content_val, t) = cap_json_value_tracked(&m.content, MAX_TRACE_BODY_CHARS);
            truncated |= t;
            obj.insert("content".to_string(), content_val);
            if let Some(name) = &m.name {
                obj.insert("name".to_string(), Value::String(name.clone()));
            }
            if let Some(tcid) = &m.tool_call_id {
                obj.insert("tool_call_id".to_string(), Value::String(tcid.clone()));
            }
            if let Some(tcs) = &m.tool_calls {
                let (v, t) = cap_json_value_tracked(&Value::Array(tcs.clone()), MAX_TRACE_BODY_CHARS);
                truncated |= t;
                obj.insert("tool_calls".to_string(), v);
            }
            if let Some(fc) = &m.function_call {
                let (v, t) = cap_json_value_tracked(fc, MAX_TRACE_BODY_CHARS);
                truncated |= t;
                obj.insert("function_call".to_string(), v);
            }
            Value::Object(obj)
        })
        .collect();
    let mut obj = serde_json::Map::new();
    obj.insert("model".to_string(), Value::String(req.model.clone()));
    obj.insert("messages".to_string(), Value::Array(msgs));
    obj.insert("stream".to_string(), Value::Bool(req.stream));
    if !req.tools.is_empty() {
        obj.insert("tools".to_string(), Value::Array(req.tools.clone()));
    }
    if let Some(tc) = &req.tool_choice {
        obj.insert("tool_choice".to_string(), tc.clone());
    }
    if let Some(ptc) = req.parallel_tool_calls {
        obj.insert("parallel_tool_calls".to_string(), Value::Bool(ptc));
    }
    if let Some(eff) = resolved_thinking
        .or(req.thinking_level.as_deref())
        .or(req.reasoning_effort.as_deref())
    {
        obj.insert("reasoning_effort".to_string(), Value::String(eff.to_string()));
    }
    if let Some(it) = req.include_thoughts {
        obj.insert("include_thoughts".to_string(), Value::Bool(it));
    }
    if let Some(ir) = req.include_reasoning {
        obj.insert("include_reasoning".to_string(), Value::Bool(ir));
    }
    if let Some(tm) = task_mode.or(req.task_mode) {
        obj.insert("task_mode".to_string(), Value::Bool(tm));
    }
    if let Some(pm) = permission_mode
        .map(|m| m.as_str())
        .or(req.permission_mode.as_deref())
    {
        obj.insert("permission_mode".to_string(), Value::String(pm.to_string()));
    }
    if let Some(acc) = account_id.or(req.account_id.as_deref()) {
        obj.insert("account_id".to_string(), Value::String(acc.to_string()));
    }
    (Value::Object(obj), truncated)
}

fn build_anthropic_replay_body(
    req: &AnthropicRequest,
    resolved_thinking: Option<&str>,
    task_mode: Option<bool>,
    permission_mode: Option<PermissionMode>,
    account_id: Option<&str>,
) -> (Value, bool) {
    let mut truncated = false;
    let msgs: Vec<Value> = req
        .messages
        .iter()
        .map(|m| {
            let (content_val, t) = cap_json_value_tracked(&m.content, MAX_TRACE_BODY_CHARS);
            truncated |= t;
            json!({
                "role": m.role,
                "content": content_val,
            })
        })
        .collect();
    let mut obj = serde_json::Map::new();
    obj.insert("model".to_string(), Value::String(req.model.clone()));
    obj.insert("messages".to_string(), Value::Array(msgs));
    obj.insert("stream".to_string(), Value::Bool(req.stream));
    if !req.system.is_null() {
        let (sys_val, t) = cap_json_value_tracked(&req.system, MAX_TRACE_BODY_CHARS);
        truncated |= t;
        obj.insert("system".to_string(), sys_val);
    }
    if !req.tools.is_empty() {
        obj.insert("tools".to_string(), Value::Array(req.tools.clone()));
    }
    if let Some(tc) = &req.tool_choice {
        obj.insert("tool_choice".to_string(), tc.clone());
    }
    if let Some(th) = &req.thinking {
        obj.insert("thinking".to_string(), th.clone());
    }
    if let Some(oc) = &req.output_config {
        obj.insert("output_config".to_string(), oc.clone());
    }
    let output_cfg_effort = req
        .output_config
        .as_ref()
        .and_then(|v| v.get("effort"))
        .and_then(|v| v.as_str());
    if let Some(eff) = resolved_thinking
        .or(req.thinking_level.as_deref())
        .or(req.reasoning_effort.as_deref())
        .or(output_cfg_effort)
    {
        obj.insert("thinking_level".to_string(), Value::String(eff.to_string()));
    }
    if let Some(it) = req.include_thoughts {
        obj.insert("include_thoughts".to_string(), Value::Bool(it));
    }
    if let Some(tm) = task_mode.or(req.task_mode) {
        obj.insert("task_mode".to_string(), Value::Bool(tm));
    }
    if let Some(pm) = permission_mode
        .map(|m| m.as_str())
        .or(req.permission_mode.as_deref())
    {
        obj.insert("permission_mode".to_string(), Value::String(pm.to_string()));
    }
    if let Some(acc) = account_id.or(req.account_id.as_deref()) {
        obj.insert("account_id".to_string(), Value::String(acc.to_string()));
    }
    (Value::Object(obj), truncated)
}

/// Gracefully cancel an in-flight turn worker upon SSE client disconnect, allowing up to
/// `grace_ms` for in-page Stop click + slot checkin before hard-aborting `turn_handle`.
async fn cancel_and_reap_turn<T>(
    cancel_handle: &TurnCancelHandle,
    turn_handle: &mut tokio::task::JoinHandle<T>,
    grace: Duration,
) -> bool {
    cancel_handle.cancel();
    match tokio::time::timeout(grace, &mut *turn_handle).await {
        Ok(_) => true,
        Err(_) => {
            turn_handle.abort();
            false
        }
    }
}

fn find_tool_stream_hold_pos(unstreamed: &str) -> Option<usize> {
    let mut best: Option<usize> = None;
    let mut consider = |pos: usize| {
        best = Some(match best {
            Some(cur) => cur.min(pos),
            None => pos,
        });
    };

    if let Some(p) = unstreamed.find('`') {
        consider(p);
    }
    if let Some(p) = unstreamed.find('{') {
        consider(p);
    }
    for marker in ["Tree 代码", "Tree Code", "Copy path", "\nJSON\n", "\nJSON\r", "\rJSON\n", "\rJSON\r"] {
        if let Some(p) = unstreamed.find(marker) {
            consider(p);
        }
    }
    if unstreamed.starts_with("JSON\n") || unstreamed.starts_with("JSON\r") {
        consider(0);
    }
    if let Some(last_nl) = unstreamed.rfind(['\n', '\r']) {
        let tail = unstreamed[last_nl + 1..].trim();
        if tail.eq_ignore_ascii_case("json") || tail.eq_ignore_ascii_case("tree") {
            consider(last_nl);
        }
    }
    best
}

fn build_thinking_signature(thinking_text: &str) -> String {
    let mut hasher = DefaultHasher::new();
    "gemini-bridge-thinking-v1".hash(&mut hasher);
    thinking_text.hash(&mut hasher);
    format!("gb_sig_{:016x}", hasher.finish())
}

#[allow(clippy::too_many_arguments)]
fn spawn_streaming_turn(
    state: GatewayState,
    protocol: &'static str,
    response_id: String,
    native_session: Option<String>,
    turn_req: TurnRequest,
    tool_specs: Vec<ToolSpec>,
    tool_directive: ToolChoiceDirective,
    last_user_text: String,
    harness: String,
    user_agent: Option<String>,
    replay_path: Option<String>,
    replay_body: Option<Value>,
    replay_truncated: bool,
) -> mpsc::UnboundedReceiver<Result<TurnStreamItem, BridgeError>> {
    let has_tools = !tool_specs.is_empty() && tool_directive.choice != ToolChoice::None;
    let mandatory_tool_choice = has_tools
        && matches!(
            tool_directive.choice,
            ToolChoice::Required | ToolChoice::Specific(_)
        );
    let include_thoughts = turn_req.include_thoughts;
    let (item_tx, item_rx) = mpsc::unbounded_channel::<Result<TurnStreamItem, BridgeError>>();
    let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<String>();
    let (thought_tx, mut thought_rx) = mpsc::unbounded_channel::<String>();
    let (meta_tx, mut meta_rx) = mpsc::unbounded_channel::<(String, Option<String>)>();
    let (cancel_handle, cancel_token) = TurnCancelHandle::new();

    let trace_model = turn_req.model.clone();
    let trace_session = turn_req.session_key.clone();
    let trace_effort = turn_req
        .thinking_level
        .clone()
        .or_else(|| state.pool.default_thinking_level());
    let trace_perm_mode = turn_req.permission_mode.map(|m| m.as_str().to_string());
    let trace_raw_input = format_trace_full_input(&turn_req.full_prompt, &turn_req.full_attachments);
    let full_input_trace = cap_text(&trace_raw_input, MAX_TRACE_BODY_CHARS);

    tokio::spawn(async move {
        let started = Instant::now();
        let pool = Arc::clone(&state.pool);
        let mut turn_handle = tokio::spawn(async move {
            pool.execute_turn_with_channels(
                turn_req,
                TurnStreamChannels {
                    delta_tx: Some(raw_tx),
                    thought_tx: include_thoughts.then_some(thought_tx),
                    meta_tx: Some(meta_tx),
                    cancel: Some(cancel_token),
                },
            )
            .await
        });

        let mut accumulated = String::new();
        let mut streamed_prose = String::new();
        let mut streamed_thoughts = String::new();
        let mut hold_for_tool_fence = mandatory_tool_choice;
        let mut emitted_any_plain = false;

        let forward_delta = |delta: String,
                             accumulated: &mut String,
                             streamed_prose: &mut String,
                             hold_for_tool_fence: &mut bool,
                             emitted_any_plain: &mut bool,
                             tx: &mpsc::UnboundedSender<Result<TurnStreamItem, BridgeError>>| {
            if !has_tools {
                if !delta.is_empty() {
                    *emitted_any_plain = true;
                    let _ = tx.send(Ok(TurnStreamItem::TextDelta(delta)));
                }
                return;
            }

            accumulated.push_str(&delta);
            if *hold_for_tool_fence {
                return;
            }

            let trimmed = accumulated.trim_start();
            if trimmed.is_empty() {
                return;
            }
            if trimmed.starts_with('`')
                || trimmed.starts_with('{')
                || trimmed.starts_with("JSON\n")
                || trimmed.starts_with("JSON\r")
                || trimmed.starts_with("Tree 代码")
                || trimmed.starts_with("Tree Code")
                || trimmed.contains("Copy path")
            {
                *hold_for_tool_fence = true;
                return;
            }
            // Wait briefly for at least 6 chars so partial opening ``` or JSON headers never leak.
            if trimmed.len() < 6 {
                return;
            }

            let unstreamed = &accumulated[streamed_prose.len()..];
            if let Some(trigger_pos) = find_tool_stream_hold_pos(unstreamed) {
                if trigger_pos > 0 {
                    let safe = unstreamed[..trigger_pos].to_string();
                    streamed_prose.push_str(&safe);
                    let _ = tx.send(Ok(TurnStreamItem::TextDelta(safe)));
                }
                *hold_for_tool_fence = true;
            } else if !unstreamed.is_empty() {
                let safe = unstreamed.to_string();
                streamed_prose.push_str(&safe);
                let _ = tx.send(Ok(TurnStreamItem::TextDelta(safe)));
            }
        };

        let mut meta_closed = false;
        let mut thought_closed = !include_thoughts;
        let mut raw_closed = false;
        let turn_res = loop {
            tokio::select! {
                biased;
                _ = item_tx.closed() => {
                    warn!(
                        protocol = protocol,
                        session = ?trace_session,
                        "SSE client disconnected; cancelling background turn_handle within {}ms",
                        SSE_DISCONNECT_GRACE_MS
                    );
                    drop(raw_rx);
                    drop(thought_rx);
                    drop(meta_rx);
                    let graceful = cancel_and_reap_turn(
                        &cancel_handle,
                        &mut turn_handle,
                        Duration::from_millis(SSE_DISCONNECT_GRACE_MS),
                    )
                    .await;
                    let dur = started.elapsed().as_millis() as u64;
                    let active_display = state.pool.accounts_manager().active_target().display_name;
                    let reason = if graceful {
                        "SSE client disconnected (stopped cleanly)"
                    } else {
                        "SSE client disconnected (turn_handle aborted after grace timeout)"
                    };
                    state
                        .push_trace(TraceEntry {
                            id: format!("tr_{}", Uuid::new_v4().simple()),
                            ts: now_unix_ts(),
                            protocol: protocol.to_string(),
                            model: trace_model.clone(),
                            served_model: trace_model,
                            effort: trace_effort,
                            account: active_display,
                            tries: 1,
                            input_tokens: 0,
                            output_tokens: 0,
                            session_key: trace_session,
                            stream: true,
                            used_incremental: false,
                            used_standby_tab: false,
                            task_mode_active: false,
                            permission_mode: trace_perm_mode.unwrap_or_else(|| {
                                state.pool.permission_broker().current_mode().as_str().to_string()
                            }),
                            permissions_handled: Vec::new(),
                            tool_calls_count: 0,
                            ttft_ms: None,
                            duration_ms: dur,
                            status: "cancelled".to_string(),
                            error: Some(reason.to_string()),
                            input_preview: preview_text(&last_user_text, 120),
                            output_preview: preview_text(&streamed_prose, 220),
                            full_input: full_input_trace,
                            full_output: cap_text(&accumulated, MAX_TRACE_BODY_CHARS),
                            replay_path,
                            replay_body,
                            replay_truncated,
                        })
                        .await;
                    return;
                }
                maybe_meta = meta_rx.recv(), if !meta_closed => {
                    match maybe_meta {
                        Some((served_model, served_effort)) => {
                            let _ = item_tx.send(Ok(TurnStreamItem::Meta {
                                served_model,
                                served_effort,
                            }));
                        }
                        None => {
                            meta_closed = true;
                        }
                    }
                }
                maybe_thought = thought_rx.recv(), if !thought_closed => {
                    match maybe_thought {
                        Some(td) if !td.is_empty() => {
                            streamed_thoughts.push_str(&td);
                            let _ = item_tx.send(Ok(TurnStreamItem::ThoughtDelta(td)));
                        }
                        Some(_) => {}
                        None => {
                            thought_closed = true;
                        }
                    }
                }
                maybe_delta = raw_rx.recv(), if !raw_closed => {
                    match maybe_delta {
                        Some(d) => {
                            forward_delta(
                                d,
                                &mut accumulated,
                                &mut streamed_prose,
                                &mut hold_for_tool_fence,
                                &mut emitted_any_plain,
                                &item_tx,
                            );
                        }
                        None => {
                            raw_closed = true;
                        }
                    }
                }
                join_res = &mut turn_handle => {
                    while let Ok((served_model, served_effort)) = meta_rx.try_recv() {
                        let _ = item_tx.send(Ok(TurnStreamItem::Meta {
                            served_model,
                            served_effort,
                        }));
                    }
                    if include_thoughts {
                        while let Ok(td) = thought_rx.try_recv() {
                            if !td.is_empty() {
                                streamed_thoughts.push_str(&td);
                                let _ = item_tx.send(Ok(TurnStreamItem::ThoughtDelta(td)));
                            }
                        }
                    }
                    while let Ok(d) = raw_rx.try_recv() {
                        forward_delta(
                            d,
                            &mut accumulated,
                            &mut streamed_prose,
                            &mut hold_for_tool_fence,
                            &mut emitted_any_plain,
                            &item_tx,
                        );
                    }
                    break match join_res {
                        Ok(r) => r,
                        Err(e) => Err(BridgeError::Other(anyhow::anyhow!("Turn worker panicked: {e}"))),
                    };
                }
            }
        };

        match turn_res {
            Ok(resp) => {
                let raw_reply = resp.content.clone();
                let (clean_text, calls) = if has_tools {
                    extract_tool_calls_with_choice(
                        &resp.content,
                        &tool_specs,
                        DEFAULT_FALLBACK_TOOL_TIMEOUT_SECS,
                        &tool_directive,
                    )
                } else {
                    (resp.content.clone(), Vec::new())
                };

                if let Err(violation_msg) =
                    validate_tool_choice_result(&calls, &tool_specs, &tool_directive)
                {
                    let err = BridgeError::CaptureFailed(violation_msg);
                    let final_effort = resp.effort_used.clone().or(trace_effort);
                    let served_model = resp.model_used.clone();
                    state.magpie_usage.record(&MagpieUsageRecord {
                        session: trace_session.clone().unwrap_or_default(),
                        native_session: native_session.clone(),
                        response_id: Some(response_id),
                        harness,
                        provider_account: resp.account_display.clone(),
                        requested_model: trace_model.clone(),
                        served_model: served_model.clone(),
                        effort: final_effort.clone(),
                        status: error_http_status_code(&err),
                        error: Some(err.to_string()),
                        tries: resp.tries,
                        input_tokens: resp.input_tokens,
                        output_tokens: resp.output_tokens,
                        duration_ms: resp.duration_ms,
                        ttft_ms: resp.ttft_ms,
                        stop_reason: String::new(),
                        user_agent,
                    });
                    state
                        .push_trace(TraceEntry {
                            id: format!("tr_{}", Uuid::new_v4().simple()),
                            ts: now_unix_ts(),
                            protocol: protocol.to_string(),
                            model: trace_model,
                            served_model,
                            effort: final_effort,
                            account: resp.account_display,
                            tries: resp.tries,
                            input_tokens: resp.input_tokens,
                            output_tokens: resp.output_tokens,
                            session_key: trace_session,
                            stream: true,
                            used_incremental: resp.used_incremental,
                            used_standby_tab: resp.used_standby_tab,
                            task_mode_active: resp.task_mode_active,
                            permission_mode: resp.permission_mode_used,
                            permissions_handled: resp.permissions_handled,
                            tool_calls_count: 0,
                            ttft_ms: resp.ttft_ms,
                            duration_ms: resp.duration_ms,
                            status: "error".to_string(),
                            error: Some(err.to_string()),
                            input_preview: preview_text(&last_user_text, 120),
                            output_preview: preview_text(&clean_text, 220),
                            full_input: full_input_trace,
                            full_output: cap_text(&raw_reply, MAX_TRACE_BODY_CHARS),
                            replay_path,
                            replay_body,
                            replay_truncated,
                        })
                        .await;
                    let _ = item_tx.send(Err(err));
                    return;
                }

                let remaining_thoughts = if include_thoughts {
                    match resp.thoughts.as_deref() {
                        Some(full_th) if !full_th.is_empty() => {
                            if streamed_thoughts.is_empty() {
                                full_th.to_string()
                            } else {
                                crate::web::pool::compute_stream_delta(&streamed_thoughts, full_th)
                                    .unwrap_or_default()
                            }
                        }
                        _ => String::new(),
                    }
                } else {
                    String::new()
                };

                let remaining_text = if !has_tools {
                    if !emitted_any_plain && !clean_text.is_empty() {
                        clean_text.clone()
                    } else {
                        String::new()
                    }
                } else if streamed_prose.is_empty() {
                    clean_text.clone()
                } else {
                    crate::web::pool::compute_stream_delta(&streamed_prose, &clean_text)
                        .unwrap_or_default()
                };

                let stop_reason = match (protocol, calls.is_empty()) {
                    ("anthropic", true) => "end_turn",
                    ("anthropic", false) => "tool_use",
                    (_, true) => "stop",
                    (_, false) => "tool_calls",
                };
                let final_effort = resp.effort_used.clone().or(trace_effort);
                let served_model = resp.model_used.clone();

                state.magpie_usage.record(&MagpieUsageRecord {
                    session: trace_session.clone().unwrap_or_default(),
                    native_session: native_session.clone(),
                    response_id: Some(response_id),
                    harness,
                    provider_account: resp.account_display.clone(),
                    requested_model: trace_model.clone(),
                    served_model: served_model.clone(),
                    effort: final_effort.clone(),
                    status: 200,
                    error: None,
                    tries: resp.tries,
                    input_tokens: resp.input_tokens,
                    output_tokens: resp.output_tokens,
                    duration_ms: resp.duration_ms,
                    ttft_ms: resp.ttft_ms,
                    stop_reason: stop_reason.to_string(),
                    user_agent,
                });

                state
                    .push_trace(TraceEntry {
                        id: format!("tr_{}", Uuid::new_v4().simple()),
                        ts: now_unix_ts(),
                        protocol: protocol.to_string(),
                        model: trace_model,
                        served_model: served_model.clone(),
                        effort: final_effort.clone(),
                        account: resp.account_display,
                        tries: resp.tries,
                        input_tokens: resp.input_tokens,
                        output_tokens: resp.output_tokens,
                        session_key: trace_session,
                        stream: true,
                        used_incremental: resp.used_incremental,
                        used_standby_tab: resp.used_standby_tab,
                        task_mode_active: resp.task_mode_active,
                        permission_mode: resp.permission_mode_used,
                        permissions_handled: resp.permissions_handled,
                        tool_calls_count: calls.len(),
                        ttft_ms: resp.ttft_ms,
                        duration_ms: resp.duration_ms,
                        status: "ok".to_string(),
                        error: None,
                        input_preview: preview_text(&last_user_text, 120),
                        output_preview: preview_text(&clean_text, 220),
                        full_input: full_input_trace,
                        full_output: cap_text(&raw_reply, MAX_TRACE_BODY_CHARS),
                        replay_path,
                        replay_body,
                        replay_truncated,
                    })
                    .await;

                let _ = item_tx.send(Ok(TurnStreamItem::Completed {
                    served_model,
                    served_effort: final_effort,
                    remaining_thoughts,
                    remaining_text,
                    tool_calls: calls,
                    input_tokens: resp.input_tokens,
                    output_tokens: resp.output_tokens,
                }));
            }
            Err(err) => {
                let dur = started.elapsed().as_millis() as u64;
                let active_display = state.pool.accounts_manager().active_target().display_name;
                state.magpie_usage.record(&MagpieUsageRecord {
                    session: trace_session.clone().unwrap_or_default(),
                    native_session,
                    response_id: Some(response_id),
                    harness,
                    provider_account: active_display.clone(),
                    requested_model: trace_model.clone(),
                    served_model: trace_model.clone(),
                    effort: trace_effort.clone(),
                    status: error_http_status_code(&err),
                    error: Some(err.to_string()),
                    tries: 1,
                    input_tokens: 0,
                    output_tokens: 0,
                    duration_ms: dur,
                    ttft_ms: None,
                    stop_reason: String::new(),
                    user_agent,
                });

                state
                    .push_trace(TraceEntry {
                        id: format!("tr_{}", Uuid::new_v4().simple()),
                        ts: now_unix_ts(),
                        protocol: protocol.to_string(),
                        model: trace_model.clone(),
                        served_model: trace_model,
                        effort: trace_effort,
                        account: active_display,
                        tries: 1,
                        input_tokens: 0,
                        output_tokens: 0,
                        session_key: trace_session,
                        stream: true,
                        used_incremental: false,
                        used_standby_tab: false,
                        task_mode_active: false,
                        permission_mode: trace_perm_mode.unwrap_or_else(|| {
                            state.pool.permission_broker().current_mode().as_str().to_string()
                        }),
                        permissions_handled: Vec::new(),
                        tool_calls_count: 0,
                        ttft_ms: None,
                        duration_ms: dur,
                        status: "error".to_string(),
                        error: Some(err.to_string()),
                        input_preview: preview_text(&last_user_text, 120),
                        output_preview: String::new(),
                        full_input: full_input_trace,
                        full_output: String::new(),
                        replay_path,
                        replay_body,
                        replay_truncated,
                    })
                    .await;
                let _ = item_tx.send(Err(err));
            }
        }
    });

    item_rx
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
    tool_choice: Option<Value>,
    #[serde(default)]
    parallel_tool_calls: Option<bool>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    thinking_level: Option<String>,
    #[serde(default)]
    include_thoughts: Option<bool>,
    #[serde(default)]
    include_reasoning: Option<bool>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    prompt_cache_key: Option<String>,
    #[serde(default)]
    task_mode: Option<bool>,
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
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
    #[serde(default)]
    tool_calls: Option<Vec<Value>>,
    #[serde(default)]
    function_call: Option<Value>,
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
    if headers
        .get("x-gemini-exec-proxy")
        .and_then(|v| v.to_str().ok())
        == Some("1")
    {
        return (
            StatusCode::LOOP_DETECTED,
            Json(json!({ "error": { "message": "Rejected recursive call from gemini-bridge exec-proxy" } })),
        )
            .into_response();
    }

    let response_id = format!("chatcmpl-{}", Uuid::new_v4().simple());
    let system_text = req
        .messages
        .iter()
        .filter(|m| m.role == "system" || m.role == "developer")
        .map(|m| extract_text_content(&m.content))
        .collect::<Vec<_>>()
        .join("\n\n");

    let tool_directive =
        parse_openai_tool_choice(req.tool_choice.as_ref(), req.parallel_tool_calls);
    let tool_specs = if state.tool_bridge_enabled && tool_directive.choice != ToolChoice::None {
        parse_openai_tools(&req.tools)
    } else {
        Vec::new()
    };

    let non_sys_msgs: Vec<&OpenAiMessage> = req
        .messages
        .iter()
        .filter(|m| m.role != "system" && m.role != "developer")
        .collect();

    let replay_path = Some("/v1/chat/completions".to_string());
    let prepared = match prepare_openai_turn_payload_with_choice(
        &tool_specs,
        &tool_directive,
        &system_text,
        &non_sys_msgs,
    ) {
        Ok(p) => p,
        Err(err) => return map_multimodal_error_http(err),
    };

    // Fast-path local title generation without consuming Gemini Web quota (only for plain-text requests).
    if prepared.full_attachments.is_empty() {
        if let Some(local_title) =
            maybe_generate_local_title(&system_text, &prepared.last_user_plain_text)
        {
            return build_openai_sync_or_static_response(
                &response_id,
                &req.model,
                None,
                req.stream,
                None,
                local_title,
                Vec::new(),
                0,
                0,
            );
        }
    }

    let last_user_text = prepared.last_user_trace_preview.clone();
    let full_input_trace = cap_text(
        &format_trace_full_input(&prepared.full_prompt, &prepared.full_attachments),
        MAX_TRACE_BODY_CHARS,
    );
    let (session_key, native_session) = resolve_session_identity(
        &headers,
        req.session_id.as_deref(),
        req.prompt_cache_key.as_deref(),
        &system_text,
        prepared.first_user_fingerprint_text.as_deref(),
    );

    let task_mode = resolve_task_mode(&headers, req.task_mode);
    let permission_mode = resolve_permission_mode(&headers, req.permission_mode.as_deref());
    let effective_perm_str = permission_mode
        .unwrap_or_else(|| state.pool.permission_broker().current_mode())
        .as_str()
        .to_string();
    let account_id = resolve_account_id(&headers, req.account_id.as_deref());
    let resolved_thinking = resolve_thinking_level(
        &headers,
        req.thinking_level.as_deref().or(req.reasoning_effort.as_deref()),
        None,
    );
    let (built_replay_body, replay_truncated) = build_openai_replay_body(
        &req,
        resolved_thinking.as_deref(),
        task_mode,
        permission_mode,
        account_id.as_deref(),
    );
    let replay_body = Some(built_replay_body);
    let include_thoughts = resolve_include_thoughts(
        &headers,
        req.include_thoughts.or(req.include_reasoning),
        None,
    );
    let effective_effort = resolved_thinking
        .clone()
        .or_else(|| state.pool.default_thinking_level());
    let (harness, user_agent) = infer_harness_from_headers(&headers);
    let turn_req = TurnRequest {
        session_key: session_key.clone(),
        model: req.model.clone(),
        thinking_level: resolved_thinking,
        include_thoughts,
        full_prompt: prepared.full_prompt,
        delta_prompt: prepared.delta_prompt,
        full_attachments: prepared.full_attachments,
        delta_attachments: prepared.delta_attachments,
        task_mode,
        permission_mode,
        account_id,
    };

    if req.stream {
        let mut item_rx = spawn_streaming_turn(
            state,
            "openai",
            response_id.clone(),
            native_session,
            turn_req,
            tool_specs,
            tool_directive,
            last_user_text,
            harness,
            user_agent,
            replay_path,
            replay_body,
            replay_truncated,
        );
        return match item_rx.recv().await {
            Some(Ok(first_item)) => {
                build_openai_live_sse(&response_id, &req.model, effective_effort.as_deref(), first_item, item_rx)
            }
            Some(Err(err)) => map_bridge_error_http(err),
            None => map_bridge_error_http(BridgeError::CaptureFailed(
                "Streaming turn ended without producing output".into(),
            )),
        };
    }

    let started = Instant::now();
    match state.pool.execute_turn(turn_req).await {
        Ok(resp) => {
            let raw_reply = resp.content.clone();
            let (clean_text, calls) =
                if !tool_specs.is_empty() && tool_directive.choice != ToolChoice::None {
                    extract_tool_calls_with_choice(
                        &resp.content,
                        &tool_specs,
                        DEFAULT_FALLBACK_TOOL_TIMEOUT_SECS,
                        &tool_directive,
                    )
                } else {
                    (resp.content, Vec::new())
                };
            if let Err(violation_msg) =
                validate_tool_choice_result(&calls, &tool_specs, &tool_directive)
            {
                let err = BridgeError::CaptureFailed(violation_msg);
                let final_effort = resp.effort_used.clone().or(effective_effort);
                let served_model = resp.model_used.clone();
                state.magpie_usage.record(&MagpieUsageRecord {
                    session: session_key.clone().unwrap_or_default(),
                    native_session,
                    response_id: Some(response_id),
                    harness,
                    provider_account: resp.account_display.clone(),
                    requested_model: req.model.clone(),
                    served_model: served_model.clone(),
                    effort: final_effort.clone(),
                    status: error_http_status_code(&err),
                    error: Some(err.to_string()),
                    tries: resp.tries,
                    input_tokens: resp.input_tokens,
                    output_tokens: resp.output_tokens,
                    duration_ms: resp.duration_ms,
                    ttft_ms: resp.ttft_ms,
                    stop_reason: String::new(),
                    user_agent,
                });
                state
                    .push_trace(TraceEntry {
                        id: format!("tr_{}", Uuid::new_v4().simple()),
                        ts: now_unix_ts(),
                        protocol: "openai".to_string(),
                        model: req.model.clone(),
                        served_model,
                        effort: final_effort,
                        account: resp.account_display,
                        tries: resp.tries,
                        input_tokens: resp.input_tokens,
                        output_tokens: resp.output_tokens,
                        session_key,
                        stream: false,
                        used_incremental: resp.used_incremental,
                        used_standby_tab: resp.used_standby_tab,
                        task_mode_active: resp.task_mode_active,
                        permission_mode: resp.permission_mode_used,
                        permissions_handled: resp.permissions_handled,
                        tool_calls_count: 0,
                        ttft_ms: resp.ttft_ms,
                        duration_ms: resp.duration_ms,
                        status: "error".to_string(),
                        error: Some(err.to_string()),
                        input_preview: preview_text(&last_user_text, 120),
                        output_preview: preview_text(&clean_text, 220),
                        full_input: full_input_trace,
                        full_output: cap_text(&raw_reply, MAX_TRACE_BODY_CHARS),
                        replay_path,
                        replay_body,
                        replay_truncated,
                    })
                    .await;
                return map_bridge_error_http(err);
            }
            let thoughts = if include_thoughts { resp.thoughts } else { None };
            let stop_reason = if calls.is_empty() { "stop" } else { "tool_calls" };
            let final_effort = resp.effort_used.clone().or(effective_effort);
            let served_model = resp.model_used.clone();
            state.magpie_usage.record(&MagpieUsageRecord {
                session: session_key.clone().unwrap_or_default(),
                native_session,
                response_id: Some(response_id.clone()),
                harness,
                provider_account: resp.account_display.clone(),
                requested_model: req.model.clone(),
                served_model: served_model.clone(),
                effort: final_effort.clone(),
                status: 200,
                error: None,
                tries: resp.tries,
                input_tokens: resp.input_tokens,
                output_tokens: resp.output_tokens,
                duration_ms: resp.duration_ms,
                ttft_ms: resp.ttft_ms,
                stop_reason: stop_reason.to_string(),
                user_agent,
            });
            state
                .push_trace(TraceEntry {
                    id: format!("tr_{}", Uuid::new_v4().simple()),
                    ts: now_unix_ts(),
                    protocol: "openai".to_string(),
                    model: req.model.clone(),
                    served_model: served_model.clone(),
                    effort: final_effort.clone(),
                    account: resp.account_display,
                    tries: resp.tries,
                    input_tokens: resp.input_tokens,
                    output_tokens: resp.output_tokens,
                    session_key,
                    stream: false,
                    used_incremental: resp.used_incremental,
                    used_standby_tab: resp.used_standby_tab,
                    task_mode_active: resp.task_mode_active,
                    permission_mode: resp.permission_mode_used,
                    permissions_handled: resp.permissions_handled,
                    tool_calls_count: calls.len(),
                    ttft_ms: resp.ttft_ms,
                    duration_ms: resp.duration_ms,
                    status: "ok".to_string(),
                    error: None,
                    input_preview: preview_text(&last_user_text, 120),
                    output_preview: preview_text(&clean_text, 220),
                    full_input: full_input_trace,
                    full_output: cap_text(&raw_reply, MAX_TRACE_BODY_CHARS),
                    replay_path,
                    replay_body,
                    replay_truncated,
                })
                .await;
            build_openai_sync_or_static_response(
                &response_id,
                &served_model,
                final_effort.as_deref(),
                false,
                thoughts,
                clean_text,
                calls,
                resp.input_tokens,
                resp.output_tokens,
            )
        }
        Err(err) => {
            let dur = started.elapsed().as_millis() as u64;
            let active_display = state.pool.accounts_manager().active_target().display_name;
            state.magpie_usage.record(&MagpieUsageRecord {
                session: session_key.clone().unwrap_or_default(),
                native_session,
                response_id: Some(response_id),
                harness,
                provider_account: active_display.clone(),
                requested_model: req.model.clone(),
                served_model: req.model.clone(),
                effort: effective_effort.clone(),
                status: error_http_status_code(&err),
                error: Some(err.to_string()),
                tries: 1,
                input_tokens: 0,
                output_tokens: 0,
                duration_ms: dur,
                ttft_ms: None,
                stop_reason: String::new(),
                user_agent,
            });
            state
                .push_trace(TraceEntry {
                    id: format!("tr_{}", Uuid::new_v4().simple()),
                    ts: now_unix_ts(),
                    protocol: "openai".to_string(),
                    model: req.model.clone(),
                    served_model: req.model.clone(),
                    effort: effective_effort,
                    account: active_display,
                    tries: 1,
                    input_tokens: 0,
                    output_tokens: 0,
                    session_key,
                    stream: false,
                    used_incremental: false,
                    used_standby_tab: false,
                    task_mode_active: false,
                    permission_mode: effective_perm_str,
                    permissions_handled: Vec::new(),
                    tool_calls_count: 0,
                    ttft_ms: None,
                    duration_ms: dur,
                    status: "error".to_string(),
                    error: Some(err.to_string()),
                    input_preview: preview_text(&last_user_text, 120),
                    output_preview: String::new(),
                    full_input: full_input_trace,
                    full_output: String::new(),
                    replay_path,
                    replay_body,
                    replay_truncated,
                })
                .await;
            map_bridge_error_http(err)
        }
    }
}

fn build_openai_delta_prompt(non_sys_msgs: &[&OpenAiMessage]) -> Option<String> {
    let last = *non_sys_msgs.last()?;
    if last.role == "user" {
        return Some(extract_text_content(&last.content));
    }
    if last.role == "tool" {
        let last_assistant_pos = non_sys_msgs
            .iter()
            .rposition(|m| m.role == "assistant")
            .map(|idx| idx + 1)
            .unwrap_or(non_sys_msgs.len().saturating_sub(1));
        let mut out = String::new();
        for m in &non_sys_msgs[last_assistant_pos..] {
            out.push_str(&format_openai_message(m));
        }
        return Some(out);
    }
    Some(format_openai_message(last))
}

fn format_openai_tool_calls(tool_calls: &[ParsedToolCall]) -> Vec<Value> {
    tool_calls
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
        .collect()
}

fn build_openai_live_sse(
    response_id: &str,
    fallback_model: &str,
    fallback_effort: Option<&str>,
    first_item: TurnStreamItem,
    rx: mpsc::UnboundedReceiver<Result<TurnStreamItem, BridgeError>>,
) -> Response {
    let id = response_id.to_string();
    let created = now_unix_ts();
    let (initial_model, initial_effort, queued_first) = match first_item {
        TurnStreamItem::Meta {
            served_model,
            served_effort,
        } => (
            served_model,
            served_effort.or_else(|| fallback_effort.map(str::to_string)),
            None,
        ),
        TurnStreamItem::Completed {
            ref served_model,
            ref served_effort,
            ..
        } => (
            served_model.clone(),
            served_effort
                .clone()
                .or_else(|| fallback_effort.map(str::to_string)),
            Some(first_item),
        ),
        other => (
            fallback_model.to_string(),
            fallback_effort.map(str::to_string),
            Some(other),
        ),
    };
    let hdr_model = initial_model.clone();
    let hdr_effort = initial_effort.clone();

    struct OpenAiSseState {
        rx: mpsc::UnboundedReceiver<Result<TurnStreamItem, BridgeError>>,
        pending: VecDeque<Event>,
        first: Option<TurnStreamItem>,
        sent_role: bool,
        done: bool,
        id: String,
        created: u64,
        model: String,
        effort: Option<String>,
    }

    let push_item_events = |st: &mut OpenAiSseState, item: TurnStreamItem| {
        match item {
            TurnStreamItem::Meta {
                served_model,
                served_effort,
            } => {
                if !served_model.is_empty() {
                    st.model = served_model;
                }
                if served_effort.is_some() {
                    st.effort = served_effort;
                }
            }
            TurnStreamItem::ThoughtDelta(thought) => {
                if thought.is_empty() {
                    return;
                }
                let mut delta = json!({ "reasoning_content": thought });
                if !st.sent_role {
                    delta["role"] = Value::String("assistant".into());
                    st.sent_role = true;
                }
                let chunk = json!({
                    "id": st.id,
                    "object": "chat.completion.chunk",
                    "created": st.created,
                    "model": st.model,
                    "choices": [{
                        "index": 0,
                        "delta": delta,
                        "finish_reason": Value::Null
                    }]
                });
                st.pending.push_back(Event::default().data(chunk.to_string()));
            }
            TurnStreamItem::TextDelta(txt) => {
                if txt.is_empty() {
                    return;
                }
                let mut delta = json!({ "content": txt });
                if !st.sent_role {
                    delta["role"] = Value::String("assistant".into());
                    st.sent_role = true;
                }
                let chunk = json!({
                    "id": st.id,
                    "object": "chat.completion.chunk",
                    "created": st.created,
                    "model": st.model,
                    "choices": [{
                        "index": 0,
                        "delta": delta,
                        "finish_reason": Value::Null
                    }]
                });
                st.pending.push_back(Event::default().data(chunk.to_string()));
            }
            TurnStreamItem::Completed {
                served_model,
                served_effort,
                remaining_thoughts,
                remaining_text,
                tool_calls,
                input_tokens,
                output_tokens,
            } => {
                if !served_model.is_empty() {
                    st.model = served_model;
                }
                if served_effort.is_some() {
                    st.effort = served_effort;
                }
                if !remaining_thoughts.is_empty() {
                    let mut t_delta = json!({ "reasoning_content": remaining_thoughts });
                    if !st.sent_role {
                        t_delta["role"] = Value::String("assistant".into());
                        st.sent_role = true;
                    }
                    let chunk = json!({
                        "id": st.id,
                        "object": "chat.completion.chunk",
                        "created": st.created,
                        "model": st.model,
                        "choices": [{
                            "index": 0,
                            "delta": t_delta,
                            "finish_reason": Value::Null
                        }]
                    });
                    st.pending.push_back(Event::default().data(chunk.to_string()));
                }
                let openai_calls = format_openai_tool_calls(&tool_calls);
                if !remaining_text.is_empty() || !openai_calls.is_empty() || !st.sent_role {
                    let mut delta = json!({});
                    if !st.sent_role {
                        delta["role"] = Value::String("assistant".into());
                        st.sent_role = true;
                    }
                    if !remaining_text.is_empty() {
                        delta["content"] = Value::String(remaining_text);
                    }
                    if !openai_calls.is_empty() {
                        delta["tool_calls"] = Value::Array(openai_calls.clone());
                    }
                    let chunk = json!({
                        "id": st.id,
                        "object": "chat.completion.chunk",
                        "created": st.created,
                        "model": st.model,
                        "choices": [{
                            "index": 0,
                            "delta": delta,
                            "finish_reason": Value::Null
                        }]
                    });
                    st.pending.push_back(Event::default().data(chunk.to_string()));
                }

                let finish_reason = if tool_calls.is_empty() {
                    "stop"
                } else {
                    "tool_calls"
                };
                let mut stop_chunk = json!({
                    "id": st.id,
                    "object": "chat.completion.chunk",
                    "created": st.created,
                    "model": st.model,
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": finish_reason
                    }],
                    "usage": {
                        "prompt_tokens": input_tokens,
                        "completion_tokens": output_tokens,
                        "total_tokens": input_tokens + output_tokens
                    }
                });
                if let Some(ref eff) = st.effort {
                    stop_chunk["x_gemini_effort"] = Value::String(eff.clone());
                }
                st.pending
                    .push_back(Event::default().data(stop_chunk.to_string()));
                st.pending.push_back(Event::default().data("[DONE]"));
                st.done = true;
            }
        }
    };

    let init = OpenAiSseState {
        rx,
        pending: VecDeque::new(),
        first: queued_first,
        sent_role: false,
        done: false,
        id,
        created,
        model: initial_model,
        effort: initial_effort,
    };

    let event_stream = stream::unfold(init, move |mut st| async move {
        loop {
            if let Some(ev) = st.pending.pop_front() {
                return Some((Ok::<Event, Infallible>(ev), st));
            }
            if st.done {
                return None;
            }
            if let Some(first) = st.first.take() {
                push_item_events(&mut st, first);
                continue;
            }
            match st.rx.recv().await {
                Some(Ok(item)) => {
                    push_item_events(&mut st, item);
                }
                Some(Err(err)) => {
                    let err_chunk = json!({
                        "error": {
                            "code": err.error_code(),
                            "message": err.to_string()
                        }
                    });
                    st.pending
                        .push_back(Event::default().data(err_chunk.to_string()));
                    st.pending.push_back(Event::default().data("[DONE]"));
                    st.done = true;
                }
                None => {
                    if !st.done {
                        st.pending.push_back(Event::default().data("[DONE]"));
                        st.done = true;
                    }
                }
            }
        }
    });

    let resp = Sse::new(event_stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(SSE_KEEPALIVE_INTERVAL_SECS)))
        .into_response();
    attach_served_headers(resp, response_id, &hdr_model, hdr_effort.as_deref())
}

#[allow(clippy::too_many_arguments)]
fn build_openai_sync_or_static_response(
    response_id: &str,
    model: &str,
    served_effort: Option<&str>,
    stream_mode: bool,
    thoughts: Option<String>,
    text: String,
    tool_calls: Vec<ParsedToolCall>,
    input_tokens: u64,
    output_tokens: u64,
) -> Response {
    let id = response_id.to_string();
    let created = now_unix_ts();
    let finish_reason = if tool_calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let openai_calls = format_openai_tool_calls(&tool_calls);
    let non_empty_thoughts = thoughts.filter(|t| !t.trim().is_empty());

    if !stream_mode {
        let mut message = json!({
            "role": "assistant",
            "content": if text.is_empty() && !openai_calls.is_empty() { Value::Null } else { Value::String(text) }
        });
        if let Some(th) = non_empty_thoughts {
            message["reasoning_content"] = Value::String(th);
        }
        if !openai_calls.is_empty() {
            message["tool_calls"] = Value::Array(openai_calls);
        }
        let mut body = json!({
            "id": id,
            "object": "chat.completion",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "message": message,
                "finish_reason": finish_reason
            }],
            "usage": {
                "prompt_tokens": input_tokens,
                "completion_tokens": output_tokens,
                "total_tokens": input_tokens + output_tokens
            }
        });
        if let Some(eff) = served_effort {
            body["x_gemini_effort"] = Value::String(eff.to_string());
        }
        let resp = Json(body).into_response();
        return attach_served_headers(resp, response_id, model, served_effort);
    }

    let mut events: Vec<Result<Event, Infallible>> = Vec::new();
    let mut delta = json!({ "role": "assistant" });
    if let Some(th) = non_empty_thoughts {
        delta["reasoning_content"] = Value::String(th);
    }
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

    let resp = Sse::new(stream::iter(events))
        .keep_alive(KeepAlive::default())
        .into_response();
    attach_served_headers(resp, response_id, model, served_effort)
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
    #[serde(default)]
    tool_choice: Option<Value>,
    #[serde(default)]
    thinking: Option<Value>,
    #[serde(default)]
    output_config: Option<Value>,
    #[serde(default)]
    thinking_level: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    include_thoughts: Option<bool>,
    #[serde(default)]
    task_mode: Option<bool>,
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnthropicCountTokensRequest {
    #[allow(dead_code)]
    #[serde(default = "default_model")]
    model: String,
    #[serde(default)]
    system: Value,
    #[serde(default)]
    messages: Vec<AnthropicMessage>,
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(default)]
    tool_choice: Option<Value>,
    #[allow(dead_code)]
    #[serde(default)]
    thinking: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct AnthropicMessage {
    role: String,
    content: Value,
}

async fn anthropic_count_tokens(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(req): Json<AnthropicCountTokensRequest>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }

    let system_text = extract_text_content(&req.system);
    let tool_directive = parse_anthropic_tool_choice(req.tool_choice.as_ref());
    let tool_specs = if tool_directive.choice != ToolChoice::None {
        parse_anthropic_tools(&req.tools)
    } else {
        Vec::new()
    };
    let prompt_for_count = build_anthropic_full_prompt_with_choice(
        &tool_specs,
        &tool_directive,
        &system_text,
        &req.messages,
    );
    let attachment_tokens = estimate_anthropic_value_attachment_tokens(&req.system)
        .saturating_add(
            req.messages
                .iter()
                .map(|m| estimate_anthropic_value_attachment_tokens(&m.content))
                .sum::<u64>(),
        );
    let input_tokens = estimate_tokens(&prompt_for_count).saturating_add(attachment_tokens);
    Json(json!({ "input_tokens": input_tokens })).into_response()
}

fn is_text_like_media_type(media_type: &str) -> bool {
    let base = media_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    base.starts_with("text/")
        || matches!(
            base.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/yaml"
                | "application/x-yaml"
                | "application/csv"
                | "application/toml"
        )
}

/// Estimate input tokens contributed by Anthropic multimodal blocks (`document` and `image`,
/// including those nested inside `tool_result.content`) without altering the text prompt sent
/// to Gemini Web.
fn estimate_anthropic_value_attachment_tokens(val: &Value) -> u64 {
    let Some(items) = val.as_array() else {
        return 0;
    };
    let mut total: u64 = 0;
    for item in items {
        let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "document" => {
                if let Some(title) = item.get("title").and_then(|v| v.as_str()) {
                    total = total.saturating_add(estimate_tokens(title));
                }
                if let Some(ctx) = item.get("context").and_then(|v| v.as_str()) {
                    total = total.saturating_add(estimate_tokens(ctx));
                }
                if let Some(source) = item.get("source").and_then(|v| v.as_object()) {
                    let src_type = source.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match src_type {
                        "text" => {
                            if let Some(data) = source.get("data").and_then(|v| v.as_str()) {
                                total = total.saturating_add(estimate_tokens(data));
                            }
                        }
                        "content" => {
                            if let Some(inner) = source.get("content") {
                                total = total
                                    .saturating_add(estimate_tokens(&extract_text_content(inner)))
                                    .saturating_add(estimate_anthropic_value_attachment_tokens(inner));
                            }
                        }
                        "base64" => {
                            let media_type = source
                                .get("media_type")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let raw_b64 = source
                                .get("data")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim();
                            if !raw_b64.is_empty() {
                                if let Ok(bytes) = decode_base64_strict(
                                    raw_b64,
                                    MAX_SINGLE_ATTACHMENT_BYTES,
                                ) {
                                    if is_text_like_media_type(media_type) {
                                        if let Ok(text) = std::str::from_utf8(&bytes) {
                                            total = total.saturating_add(estimate_tokens(text));
                                        } else {
                                            total = total.saturating_add(
                                                ((bytes.len() as u64) + 3)
                                                    .saturating_div(4)
                                                    .max(1),
                                            );
                                        }
                                    } else {
                                        total = total.saturating_add(
                                            ((bytes.len() as u64) + 3)
                                                .saturating_div(4)
                                                .max(1),
                                        );
                                    }
                                } else {
                                    let approx_bytes = (raw_b64.len() as u64 * 3) / 4;
                                    total = total.saturating_add(
                                        approx_bytes.saturating_add(3).saturating_div(4).max(1),
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "image" => {
                if let Some(source) = item.get("source").and_then(|v| v.as_object()) {
                    if source.get("type").and_then(|v| v.as_str()) == Some("base64") {
                        let raw_b64 = source
                            .get("data")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        if !raw_b64.is_empty() {
                            let decoded_len = decode_base64_strict(
                                raw_b64,
                                MAX_SINGLE_ATTACHMENT_BYTES,
                            )
                            .map(|b| b.len() as u64)
                            .unwrap_or_else(|_| (raw_b64.len() as u64 * 3) / 4);
                            total = total.saturating_add(decoded_len.saturating_div(64).max(85));
                        }
                    }
                }
            }
            "tool_result" => {
                if let Some(inner) = item.get("content") {
                    total = total.saturating_add(estimate_anthropic_value_attachment_tokens(inner));
                }
            }
            _ => {}
        }
    }
    total
}

async fn anthropic_messages(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(req): Json<AnthropicRequest>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.api_key.as_deref()) {
        return resp;
    }
    if headers
        .get("x-gemini-exec-proxy")
        .and_then(|v| v.to_str().ok())
        == Some("1")
    {
        return (
            StatusCode::LOOP_DETECTED,
            Json(json!({ "error": { "message": "Rejected recursive call from gemini-bridge exec-proxy" } })),
        )
            .into_response();
    }

    let response_id = format!("msg_{}", Uuid::new_v4().simple());
    let system_text = extract_text_content(&req.system);

    let tool_directive = parse_anthropic_tool_choice(req.tool_choice.as_ref());
    let tool_specs = if state.tool_bridge_enabled && tool_directive.choice != ToolChoice::None {
        parse_anthropic_tools(&req.tools)
    } else {
        Vec::new()
    };

    let replay_path = Some("/v1/messages".to_string());
    let prepared = match prepare_anthropic_turn_payload_with_choice(
        &tool_specs,
        &tool_directive,
        &system_text,
        &req.messages,
    ) {
        Ok(p) => p,
        Err(err) => return map_multimodal_error_http(err),
    };

    if prepared.full_attachments.is_empty() {
        if let Some(local_title) =
            maybe_generate_local_title(&system_text, &prepared.last_user_plain_text)
        {
            return build_anthropic_sync_or_static_response(
                &response_id,
                &req.model,
                None,
                req.stream,
                None,
                local_title,
                Vec::new(),
                0,
                0,
            );
        }
    }

    let last_user_text = prepared.last_user_trace_preview.clone();
    let full_input_trace = cap_text(
        &format_trace_full_input(&prepared.full_prompt, &prepared.full_attachments),
        MAX_TRACE_BODY_CHARS,
    );

    let (session_key, native_session) = resolve_session_identity(
        &headers,
        None,
        None,
        &system_text,
        prepared.first_user_fingerprint_text.as_deref(),
    );

    let task_mode = resolve_task_mode(&headers, req.task_mode);
    let permission_mode = resolve_permission_mode(&headers, req.permission_mode.as_deref());
    let effective_perm_str = permission_mode
        .unwrap_or_else(|| state.pool.permission_broker().current_mode())
        .as_str()
        .to_string();
    let output_cfg_effort = req
        .output_config
        .as_ref()
        .and_then(|v| v.get("effort"))
        .and_then(|v| v.as_str());
    let resolved_thinking = resolve_thinking_level(
        &headers,
        req.thinking_level
            .as_deref()
            .or(req.reasoning_effort.as_deref())
            .or(output_cfg_effort),
        req.thinking.as_ref(),
    );
    let include_thoughts =
        resolve_include_thoughts(&headers, req.include_thoughts, req.thinking.as_ref());
    let effective_effort = resolved_thinking
        .clone()
        .or_else(|| state.pool.default_thinking_level());
    let account_id = resolve_account_id(&headers, req.account_id.as_deref());
    let (built_replay_body, replay_truncated) = build_anthropic_replay_body(
        &req,
        resolved_thinking.as_deref(),
        task_mode,
        permission_mode,
        account_id.as_deref(),
    );
    let replay_body = Some(built_replay_body);
    let (harness, user_agent) = infer_harness_from_headers(&headers);
    let turn_req = TurnRequest {
        session_key: session_key.clone(),
        model: req.model.clone(),
        thinking_level: resolved_thinking,
        include_thoughts,
        full_prompt: prepared.full_prompt,
        delta_prompt: prepared.delta_prompt,
        full_attachments: prepared.full_attachments,
        delta_attachments: prepared.delta_attachments,
        task_mode,
        permission_mode,
        account_id,
    };

    if req.stream {
        let mut item_rx = spawn_streaming_turn(
            state,
            "anthropic",
            response_id.clone(),
            native_session,
            turn_req,
            tool_specs,
            tool_directive,
            last_user_text,
            harness,
            user_agent,
            replay_path,
            replay_body,
            replay_truncated,
        );
        return match item_rx.recv().await {
            Some(Ok(first_item)) => build_anthropic_live_sse(
                &response_id,
                &req.model,
                effective_effort.as_deref(),
                first_item,
                item_rx,
            ),
            Some(Err(err)) => map_bridge_error_http(err),
            None => map_bridge_error_http(BridgeError::CaptureFailed(
                "Streaming turn ended without producing output".into(),
            )),
        };
    }

    let started = Instant::now();
    match state.pool.execute_turn(turn_req).await {
        Ok(resp) => {
            let raw_reply = resp.content.clone();
            let (clean_text, calls) =
                if !tool_specs.is_empty() && tool_directive.choice != ToolChoice::None {
                    extract_tool_calls_with_choice(
                        &resp.content,
                        &tool_specs,
                        DEFAULT_FALLBACK_TOOL_TIMEOUT_SECS,
                        &tool_directive,
                    )
                } else {
                    (resp.content, Vec::new())
                };
            if let Err(violation_msg) =
                validate_tool_choice_result(&calls, &tool_specs, &tool_directive)
            {
                let err = BridgeError::CaptureFailed(violation_msg);
                let final_effort = resp.effort_used.clone().or(effective_effort);
                let served_model = resp.model_used.clone();
                state.magpie_usage.record(&MagpieUsageRecord {
                    session: session_key.clone().unwrap_or_default(),
                    native_session,
                    response_id: Some(response_id),
                    harness,
                    provider_account: resp.account_display.clone(),
                    requested_model: req.model.clone(),
                    served_model: served_model.clone(),
                    effort: final_effort.clone(),
                    status: error_http_status_code(&err),
                    error: Some(err.to_string()),
                    tries: resp.tries,
                    input_tokens: resp.input_tokens,
                    output_tokens: resp.output_tokens,
                    duration_ms: resp.duration_ms,
                    ttft_ms: resp.ttft_ms,
                    stop_reason: String::new(),
                    user_agent,
                });
                state
                    .push_trace(TraceEntry {
                        id: format!("tr_{}", Uuid::new_v4().simple()),
                        ts: now_unix_ts(),
                        protocol: "anthropic".to_string(),
                        model: req.model.clone(),
                        served_model,
                        effort: final_effort,
                        account: resp.account_display,
                        tries: resp.tries,
                        input_tokens: resp.input_tokens,
                        output_tokens: resp.output_tokens,
                        session_key,
                        stream: false,
                        used_incremental: resp.used_incremental,
                        used_standby_tab: resp.used_standby_tab,
                        task_mode_active: resp.task_mode_active,
                        permission_mode: resp.permission_mode_used,
                        permissions_handled: resp.permissions_handled,
                        tool_calls_count: 0,
                        ttft_ms: resp.ttft_ms,
                        duration_ms: resp.duration_ms,
                        status: "error".to_string(),
                        error: Some(err.to_string()),
                        input_preview: preview_text(&last_user_text, 120),
                        output_preview: preview_text(&clean_text, 220),
                        full_input: full_input_trace,
                        full_output: cap_text(&raw_reply, MAX_TRACE_BODY_CHARS),
                        replay_path,
                        replay_body,
                        replay_truncated,
                    })
                    .await;
                return map_bridge_error_http(err);
            }
            let thoughts = if include_thoughts { resp.thoughts } else { None };
            let stop_reason = if calls.is_empty() { "end_turn" } else { "tool_use" };
            let final_effort = resp.effort_used.clone().or(effective_effort);
            let served_model = resp.model_used.clone();
            state.magpie_usage.record(&MagpieUsageRecord {
                session: session_key.clone().unwrap_or_default(),
                native_session,
                response_id: Some(response_id.clone()),
                harness,
                provider_account: resp.account_display.clone(),
                requested_model: req.model.clone(),
                served_model: served_model.clone(),
                effort: final_effort.clone(),
                status: 200,
                error: None,
                tries: resp.tries,
                input_tokens: resp.input_tokens,
                output_tokens: resp.output_tokens,
                duration_ms: resp.duration_ms,
                ttft_ms: resp.ttft_ms,
                stop_reason: stop_reason.to_string(),
                user_agent,
            });
            state
                .push_trace(TraceEntry {
                    id: format!("tr_{}", Uuid::new_v4().simple()),
                    ts: now_unix_ts(),
                    protocol: "anthropic".to_string(),
                    model: req.model.clone(),
                    served_model: served_model.clone(),
                    effort: final_effort.clone(),
                    account: resp.account_display,
                    tries: resp.tries,
                    input_tokens: resp.input_tokens,
                    output_tokens: resp.output_tokens,
                    session_key,
                    stream: false,
                    used_incremental: resp.used_incremental,
                    used_standby_tab: resp.used_standby_tab,
                    task_mode_active: resp.task_mode_active,
                    permission_mode: resp.permission_mode_used,
                    permissions_handled: resp.permissions_handled,
                    tool_calls_count: calls.len(),
                    ttft_ms: resp.ttft_ms,
                    duration_ms: resp.duration_ms,
                    status: "ok".to_string(),
                    error: None,
                    input_preview: preview_text(&last_user_text, 120),
                    output_preview: preview_text(&clean_text, 220),
                    full_input: full_input_trace,
                    full_output: cap_text(&raw_reply, MAX_TRACE_BODY_CHARS),
                    replay_path,
                    replay_body,
                    replay_truncated,
                })
                .await;
            build_anthropic_sync_or_static_response(
                &response_id,
                &served_model,
                final_effort.as_deref(),
                false,
                thoughts,
                clean_text,
                calls,
                resp.input_tokens,
                resp.output_tokens,
            )
        }
        Err(err) => {
            let dur = started.elapsed().as_millis() as u64;
            let active_display = state.pool.accounts_manager().active_target().display_name;
            state.magpie_usage.record(&MagpieUsageRecord {
                session: session_key.clone().unwrap_or_default(),
                native_session,
                response_id: Some(response_id),
                harness,
                provider_account: active_display.clone(),
                requested_model: req.model.clone(),
                served_model: req.model.clone(),
                effort: effective_effort.clone(),
                status: error_http_status_code(&err),
                error: Some(err.to_string()),
                tries: 1,
                input_tokens: 0,
                output_tokens: 0,
                duration_ms: dur,
                ttft_ms: None,
                stop_reason: String::new(),
                user_agent,
            });
            state
                .push_trace(TraceEntry {
                    id: format!("tr_{}", Uuid::new_v4().simple()),
                    ts: now_unix_ts(),
                    protocol: "anthropic".to_string(),
                    model: req.model.clone(),
                    served_model: req.model.clone(),
                    effort: effective_effort,
                    account: active_display,
                    tries: 1,
                    input_tokens: 0,
                    output_tokens: 0,
                    session_key,
                    stream: false,
                    used_incremental: false,
                    used_standby_tab: false,
                    task_mode_active: false,
                    permission_mode: effective_perm_str,
                    permissions_handled: Vec::new(),
                    tool_calls_count: 0,
                    ttft_ms: None,
                    duration_ms: dur,
                    status: "error".to_string(),
                    error: Some(err.to_string()),
                    input_preview: preview_text(&last_user_text, 120),
                    output_preview: String::new(),
                    full_input: full_input_trace,
                    full_output: String::new(),
                    replay_path,
                    replay_body,
                    replay_truncated,
                })
                .await;
            map_bridge_error_http(err)
        }
    }
}

fn build_anthropic_live_sse(
    response_id: &str,
    fallback_model: &str,
    fallback_effort: Option<&str>,
    first_item: TurnStreamItem,
    rx: mpsc::UnboundedReceiver<Result<TurnStreamItem, BridgeError>>,
) -> Response {
    let msg_id = response_id.to_string();
    let (initial_model, initial_effort, queued_first) = match first_item {
        TurnStreamItem::Meta {
            served_model,
            served_effort,
        } => (
            served_model,
            served_effort.or_else(|| fallback_effort.map(str::to_string)),
            None,
        ),
        TurnStreamItem::Completed {
            ref served_model,
            ref served_effort,
            ..
        } => (
            served_model.clone(),
            served_effort
                .clone()
                .or_else(|| fallback_effort.map(str::to_string)),
            Some(first_item),
        ),
        other => (
            fallback_model.to_string(),
            fallback_effort.map(str::to_string),
            Some(other),
        ),
    };
    let hdr_model = initial_model.clone();
    let hdr_effort = initial_effort.clone();

    struct AnthropicSseState {
        rx: mpsc::UnboundedReceiver<Result<TurnStreamItem, BridgeError>>,
        pending: VecDeque<Event>,
        first: Option<TurnStreamItem>,
        started_msg: bool,
        thinking_block_open: bool,
        current_thinking_buf: String,
        text_block_open: bool,
        next_block_idx: usize,
        done: bool,
        msg_id: String,
        model: String,
    }

    let ensure_msg_started = |st: &mut AnthropicSseState| {
        if !st.started_msg {
            st.started_msg = true;
            st.pending
                .push_back(Event::default().event("message_start").data(
                    json!({
                        "type": "message_start",
                        "message": {
                            "id": st.msg_id,
                            "type": "message",
                            "role": "assistant",
                            "model": st.model,
                            "content": [],
                            "stop_reason": Value::Null,
                            "stop_sequence": Value::Null,
                            "usage": { "input_tokens": 0, "output_tokens": 0 }
                        }
                    })
                    .to_string(),
                ));
        }
    };

    let ensure_thinking_block_open = |st: &mut AnthropicSseState| {
        if !st.thinking_block_open {
            st.thinking_block_open = true;
            st.current_thinking_buf.clear();
            let idx = st.next_block_idx;
            st.pending
                .push_back(Event::default().event("content_block_start").data(
                    json!({
                        "type": "content_block_start",
                        "index": idx,
                        "content_block": { "type": "thinking", "thinking": "" }
                    })
                    .to_string(),
                ));
        }
    };

    let close_thinking_block_if_open = |st: &mut AnthropicSseState| {
        if st.thinking_block_open {
            let idx = st.next_block_idx;
            let sig = build_thinking_signature(&st.current_thinking_buf);
            st.pending
                .push_back(Event::default().event("content_block_delta").data(
                    json!({
                        "type": "content_block_delta",
                        "index": idx,
                        "delta": { "type": "signature_delta", "signature": sig }
                    })
                    .to_string(),
                ));
            st.pending
                .push_back(Event::default().event("content_block_stop").data(
                    json!({ "type": "content_block_stop", "index": idx }).to_string(),
                ));
            st.thinking_block_open = false;
            st.current_thinking_buf.clear();
            st.next_block_idx += 1;
        }
    };

    let ensure_text_block_open = |st: &mut AnthropicSseState| {
        if !st.text_block_open {
            st.text_block_open = true;
            let idx = st.next_block_idx;
            st.pending
                .push_back(Event::default().event("content_block_start").data(
                    json!({
                        "type": "content_block_start",
                        "index": idx,
                        "content_block": { "type": "text", "text": "" }
                    })
                    .to_string(),
                ));
        }
    };

    let close_text_block_if_open = |st: &mut AnthropicSseState| {
        if st.text_block_open {
            let idx = st.next_block_idx;
            st.pending
                .push_back(Event::default().event("content_block_stop").data(
                    json!({ "type": "content_block_stop", "index": idx }).to_string(),
                ));
            st.text_block_open = false;
            st.next_block_idx += 1;
        }
    };

    let push_item_events = move |st: &mut AnthropicSseState, item: TurnStreamItem| {
        if let TurnStreamItem::Meta {
            served_model,
            served_effort: _,
        } = item
        {
            if !served_model.is_empty() {
                st.model = served_model;
            }
            return;
        }
        if let TurnStreamItem::Completed {
            ref served_model, ..
        } = item
        {
            if !served_model.is_empty() {
                st.model = served_model.clone();
            }
        }
        ensure_msg_started(st);
        match item {
            TurnStreamItem::Meta { .. } => {}
            TurnStreamItem::ThoughtDelta(thought) => {
                if thought.is_empty() {
                    return;
                }
                close_text_block_if_open(st);
                ensure_thinking_block_open(st);
                st.current_thinking_buf.push_str(&thought);
                let idx = st.next_block_idx;
                st.pending
                    .push_back(Event::default().event("content_block_delta").data(
                        json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": { "type": "thinking_delta", "thinking": thought }
                        })
                        .to_string(),
                    ));
            }
            TurnStreamItem::TextDelta(txt) => {
                if txt.is_empty() {
                    return;
                }
                close_thinking_block_if_open(st);
                ensure_text_block_open(st);
                let idx = st.next_block_idx;
                st.pending
                    .push_back(Event::default().event("content_block_delta").data(
                        json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": { "type": "text_delta", "text": txt }
                        })
                        .to_string(),
                    ));
            }
            TurnStreamItem::Completed {
                served_model: _,
                served_effort: _,
                remaining_thoughts,
                remaining_text,
                tool_calls,
                input_tokens: _,
                output_tokens,
            } => {
                if !remaining_thoughts.is_empty() {
                    close_text_block_if_open(st);
                    ensure_thinking_block_open(st);
                    st.current_thinking_buf.push_str(&remaining_thoughts);
                    let idx = st.next_block_idx;
                    st.pending
                        .push_back(Event::default().event("content_block_delta").data(
                            json!({
                                "type": "content_block_delta",
                                "index": idx,
                                "delta": { "type": "thinking_delta", "thinking": remaining_thoughts }
                            })
                            .to_string(),
                        ));
                }
                close_thinking_block_if_open(st);

                if !remaining_text.is_empty()
                    || (tool_calls.is_empty() && !st.text_block_open && st.next_block_idx == 0)
                {
                    ensure_text_block_open(st);
                    if !remaining_text.is_empty() {
                        let idx = st.next_block_idx;
                        st.pending
                            .push_back(Event::default().event("content_block_delta").data(
                                json!({
                                    "type": "content_block_delta",
                                    "index": idx,
                                    "delta": { "type": "text_delta", "text": remaining_text }
                                })
                                .to_string(),
                            ));
                    }
                }

                close_text_block_if_open(st);

                for call in &tool_calls {
                    let idx = st.next_block_idx;
                    st.next_block_idx += 1;
                    let input_json = serde_json::to_string(&call.arguments)
                        .unwrap_or_else(|_| "{}".into());
                    st.pending
                        .push_back(Event::default().event("content_block_start").data(
                            json!({
                                "type": "content_block_start",
                                "index": idx,
                                "content_block": {
                                    "type": "tool_use",
                                    "id": call.id,
                                    "name": call.name,
                                    "input": {}
                                }
                            })
                            .to_string(),
                        ));
                    st.pending
                        .push_back(Event::default().event("content_block_delta").data(
                            json!({
                                "type": "content_block_delta",
                                "index": idx,
                                "delta": {
                                    "type": "input_json_delta",
                                    "partial_json": input_json
                                }
                            })
                            .to_string(),
                        ));
                    st.pending
                        .push_back(Event::default().event("content_block_stop").data(
                            json!({ "type": "content_block_stop", "index": idx }).to_string(),
                        ));
                }

                let stop_reason = if tool_calls.is_empty() {
                    "end_turn"
                } else {
                    "tool_use"
                };
                st.pending
                    .push_back(Event::default().event("message_delta").data(
                        json!({
                            "type": "message_delta",
                            "delta": { "stop_reason": stop_reason, "stop_sequence": Value::Null },
                            "usage": { "output_tokens": output_tokens }
                        })
                        .to_string(),
                    ));
                st.pending
                    .push_back(Event::default().event("message_stop").data(
                        json!({ "type": "message_stop" }).to_string(),
                    ));
                st.done = true;
            }
        }
    };

    let init = AnthropicSseState {
        rx,
        pending: VecDeque::new(),
        first: queued_first,
        started_msg: false,
        thinking_block_open: false,
        current_thinking_buf: String::new(),
        text_block_open: false,
        next_block_idx: 0,
        done: false,
        msg_id,
        model: initial_model,
    };

    let event_stream = stream::unfold(init, move |mut st| async move {
        loop {
            if let Some(ev) = st.pending.pop_front() {
                return Some((Ok::<Event, Infallible>(ev), st));
            }
            if st.done {
                return None;
            }
            if let Some(first) = st.first.take() {
                push_item_events(&mut st, first);
                continue;
            }
            match st.rx.recv().await {
                Some(Ok(item)) => {
                    push_item_events(&mut st, item);
                }
                Some(Err(err)) => {
                    st.pending.push_back(
                        Event::default().event("error").data(
                            json!({
                                "type": "error",
                                "error": {
                                    "type": err.error_code(),
                                    "message": err.to_string()
                                }
                            })
                            .to_string(),
                        ),
                    );
                    st.done = true;
                }
                None => {
                    st.done = true;
                }
            }
        }
    });

    let resp = Sse::new(event_stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(SSE_KEEPALIVE_INTERVAL_SECS)))
        .into_response();
    attach_served_headers(resp, response_id, &hdr_model, hdr_effort.as_deref())
}

#[allow(clippy::too_many_arguments)]
fn build_anthropic_sync_or_static_response(
    response_id: &str,
    model: &str,
    served_effort: Option<&str>,
    stream_mode: bool,
    thoughts: Option<String>,
    text: String,
    tool_calls: Vec<ParsedToolCall>,
    input_tokens: u64,
    output_tokens: u64,
) -> Response {
    let msg_id = response_id.to_string();
    let stop_reason = if tool_calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };

    let mut content_blocks: Vec<Value> = Vec::new();
    if let Some(th) = thoughts.filter(|s| !s.trim().is_empty()) {
        let sig = build_thinking_signature(&th);
        content_blocks.push(json!({ "type": "thinking", "thinking": th, "signature": sig }));
    }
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
        let resp = Json(json!({
            "id": msg_id,
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": content_blocks,
            "stop_reason": stop_reason,
            "stop_sequence": Value::Null,
            "usage": { "input_tokens": input_tokens, "output_tokens": output_tokens }
        }))
        .into_response();
        return attach_served_headers(resp, response_id, model, served_effort);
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
                "usage": { "input_tokens": input_tokens, "output_tokens": 0 }
            }
        })
        .to_string(),
    )));

    for (idx, block) in content_blocks.iter().enumerate() {
        let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("text");
        if block_type == "thinking" {
            let th = block.get("thinking").and_then(|v| v.as_str()).unwrap_or("");
            let sig = block
                .get("signature")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| build_thinking_signature(th));
            events.push(Ok(Event::default().event("content_block_start").data(
                json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": { "type": "thinking", "thinking": "" }
                })
                .to_string(),
            )));
            events.push(Ok(Event::default().event("content_block_delta").data(
                json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": { "type": "thinking_delta", "thinking": th }
                })
                .to_string(),
            )));
            events.push(Ok(Event::default().event("content_block_delta").data(
                json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": { "type": "signature_delta", "signature": sig }
                })
                .to_string(),
            )));
            events.push(Ok(Event::default().event("content_block_stop").data(
                json!({ "type": "content_block_stop", "index": idx }).to_string(),
            )));
        } else if block_type == "text" {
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
            let input_json = serde_json::to_string(block.get("input").unwrap_or(&json!({})))
                .unwrap_or_else(|_| "{}".into());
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
            "usage": { "output_tokens": output_tokens }
        })
        .to_string(),
    )));
    events.push(Ok(Event::default()
        .event("message_stop")
        .data(json!({ "type": "message_stop" }).to_string())));

    let resp = Sse::new(stream::iter(events))
        .keep_alive(KeepAlive::default())
        .into_response();
    attach_served_headers(resp, response_id, model, served_effort)
}

// ============================================================================
// Helpers & Embedded Status Console
// ============================================================================

fn resolve_task_mode(headers: &HeaderMap, explicit: Option<bool>) -> Option<bool> {
    if explicit.is_some() {
        return explicit;
    }
    headers
        .get("x-gemini-mode")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
            "task" | "tasks" => Some(true),
            "chat" => Some(false),
            _ => None,
        })
}

fn resolve_permission_mode(headers: &HeaderMap, explicit: Option<&str>) -> Option<PermissionMode> {
    if let Some(parsed) = explicit.and_then(PermissionMode::parse_str) {
        return Some(parsed);
    }
    headers
        .get("x-gemini-permission-mode")
        .and_then(|v| v.to_str().ok())
        .and_then(PermissionMode::parse_str)
}

fn resolve_thinking_level(
    headers: &HeaderMap,
    explicit: Option<&str>,
    anthropic_thinking: Option<&Value>,
) -> Option<String> {
    if let Some(norm) = crate::web::pool::normalize_thinking_level(explicit) {
        return Some(norm);
    }
    if let Some(th) = anthropic_thinking {
        if let Some(s) = th.as_str() {
            if let Some(norm) = crate::web::pool::normalize_thinking_level(Some(s)) {
                return Some(norm);
            }
        } else if let Some(obj) = th.as_object() {
            if let Some(eff) = obj.get("effort").and_then(|v| v.as_str()) {
                if let Some(norm) = crate::web::pool::normalize_thinking_level(Some(eff)) {
                    return Some(norm);
                }
            }
            let kind = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if kind.eq_ignore_ascii_case("enabled") || kind.eq_ignore_ascii_case("adaptive") {
                let budget = obj
                    .get("budget_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(16_000);
                let mapped = if budget >= 16_000 {
                    "high"
                } else if budget >= 4_000 {
                    "medium"
                } else {
                    "low"
                };
                return Some(mapped.to_string());
            }
        }
    }
    for key in ["x-gemini-thinking", "x-thinking-level", "x-reasoning-effort"] {
        if let Some(val) = headers.get(key).and_then(|v| v.to_str().ok()) {
            if let Some(norm) = crate::web::pool::normalize_thinking_level(Some(val)) {
                return Some(norm);
            }
        }
    }
    None
}

fn resolve_include_thoughts(
    headers: &HeaderMap,
    explicit: Option<bool>,
    anthropic_thinking: Option<&Value>,
) -> bool {
    if let Some(flag) = explicit {
        return flag;
    }
    if let Some(raw) = headers
        .get("x-gemini-include-thoughts")
        .and_then(|v| v.to_str().ok())
    {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => return true,
            "0" | "false" | "no" | "off" => return false,
            _ => {}
        }
    }
    if let Some(th) = anthropic_thinking {
        if let Some(obj) = th.as_object() {
            if let Some(kind) = obj.get("type").and_then(|v| v.as_str()) {
                let low = kind.trim().to_ascii_lowercase();
                if low == "enabled" || low == "adaptive" {
                    return true;
                }
                if low == "disabled" {
                    return false;
                }
            }
        }
    }
    false
}

fn resolve_account_id(headers: &HeaderMap, explicit: Option<&str>) -> Option<String> {
    if let Some(id) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(id.to_string());
    }
    headers
        .get("x-gemini-account")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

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
                    "thinking" | "redacted_thinking" => None,
                    "tool_result" => {
                        let id = item.get("tool_use_id").and_then(|v| v.as_str()).unwrap_or("");
                        let inner = item
                            .get("content")
                            .map(extract_text_content)
                            .unwrap_or_default();
                        Some(format!("[Tool Result {id}]\n{inner}"))
                    }
                    "tool_use" => {
                        let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
                        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let input = item.get("input").cloned().unwrap_or_else(|| json!({}));
                        if id.is_empty() {
                            Some(format!("[Assistant Tool Call {name}] {input}"))
                        } else {
                            Some(format!("[Assistant Tool Call {name} ({id})] {input}"))
                        }
                    }
                    _ => item.get("text").and_then(|v| v.as_str()).map(String::from),
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Build cold-start OpenAI prompt. When there is only a single `user` message (even with `system`
/// or `tools` headers), omit the `[USER]` role wrapper so Gemini Web never misclassifies it as
/// prompt-injection role spoofing.
#[allow(dead_code)]
fn build_openai_full_prompt(
    tool_specs: &[ToolSpec],
    system_text: &str,
    non_sys_msgs: &[&OpenAiMessage],
) -> String {
    build_openai_full_prompt_with_choice(
        tool_specs,
        &ToolChoiceDirective::default(),
        system_text,
        non_sys_msgs,
    )
}

fn build_openai_full_prompt_with_choice(
    tool_specs: &[ToolSpec],
    tool_directive: &ToolChoiceDirective,
    system_text: &str,
    non_sys_msgs: &[&OpenAiMessage],
) -> String {
    let mut p = String::new();
    if !tool_specs.is_empty() && tool_directive.choice != ToolChoice::None {
        p.push_str(&build_tool_bridge_instructions_with_choice(
            tool_specs,
            tool_directive,
        ));
    }
    if !system_text.is_empty() {
        p.push_str(&format!("=== SYSTEM ===\n{system_text}\n=== END SYSTEM ===\n\n"));
    }
    if non_sys_msgs.len() == 1 && non_sys_msgs[0].role == "user" {
        p.push_str(&extract_text_content(&non_sys_msgs[0].content));
    } else {
        for msg in non_sys_msgs {
            p.push_str(&format_openai_message(msg));
        }
    }
    p
}

/// Build cold-start Anthropic prompt, omitting `[USER]` on single-turn user requests.
#[allow(dead_code)]
fn build_anthropic_full_prompt(
    tool_specs: &[ToolSpec],
    system_text: &str,
    messages: &[AnthropicMessage],
) -> String {
    build_anthropic_full_prompt_with_choice(
        tool_specs,
        &ToolChoiceDirective::default(),
        system_text,
        messages,
    )
}

fn build_anthropic_full_prompt_with_choice(
    tool_specs: &[ToolSpec],
    tool_directive: &ToolChoiceDirective,
    system_text: &str,
    messages: &[AnthropicMessage],
) -> String {
    let mut p = String::new();
    if !tool_specs.is_empty() && tool_directive.choice != ToolChoice::None {
        p.push_str(&build_tool_bridge_instructions_with_choice(
            tool_specs,
            tool_directive,
        ));
    }
    if !system_text.is_empty() {
        p.push_str(&format!("=== CONTEXT ===\n{system_text}\n=== END CONTEXT ===\n\n"));
    }
    if messages.len() == 1 && messages[0].role == "user" {
        let raw = extract_text_content(&messages[0].content);
        p.push_str(&raw);
    } else {
        for msg in messages {
            p.push_str(&format_anthropic_message(msg));
        }
    }
    p
}

fn format_openai_tool_call_item(tc: &Value) -> Option<String> {
    let id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
    let func = tc.get("function").filter(|v| v.is_object()).unwrap_or(tc);
    let name = func.get("name").and_then(|v| v.as_str())?.trim();
    if name.is_empty() {
        return None;
    }
    let args_str = match func.get("arguments").or_else(|| func.get("input")) {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                "{}".to_string()
            } else {
                trimmed.to_string()
            }
        }
        Some(other) if !other.is_null() => {
            serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string())
        }
        _ => "{}".to_string(),
    };
    if id.is_empty() {
        Some(format!("[Assistant Tool Call {name}] {args_str}"))
    } else {
        Some(format!("[Assistant Tool Call {name} ({id})] {args_str}"))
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
        "assistant" => {
            let mut parts: Vec<String> = Vec::new();
            if !text.trim().is_empty() {
                parts.push(text);
            }
            if let Some(calls) = &msg.tool_calls {
                for tc in calls {
                    if let Some(formatted) = format_openai_tool_call_item(tc) {
                        parts.push(formatted);
                    }
                }
            }
            if let Some(fc) = &msg.function_call {
                if fc.is_object() {
                    if let Some(formatted) = format_openai_tool_call_item(fc) {
                        parts.push(formatted);
                    }
                }
            }
            format!("[ASSISTANT]\n{}\n\n", parts.join("\n"))
        }
        other => format!("[{}]\n{}\n\n", other.to_uppercase(), text),
    }
}

fn format_anthropic_message(msg: &AnthropicMessage) -> String {
    let text = extract_text_content(&msg.content);
    format!("[{}]\n{}\n\n", msg.role.to_uppercase(), text)
}

/// Resolve `(session_key, explicit_native_session)` from request body or Pi/OpenRouter/OpenAI session headers.
/// When Pi's `sendSessionAffinityHeaders` or `prompt_cache_key` is active, `explicit_native_session`
/// preserves Pi's exact UUID so Flow Coding (`resolve_route` & `MagpieTail`) verifies `(native_session, response_id)`.
fn resolve_session_identity(
    headers: &HeaderMap,
    explicit: Option<&str>,
    prompt_cache_key: Option<&str>,
    system_text: &str,
    first_user_text: Option<&str>,
) -> (Option<String>, Option<String>) {
    if let Some(s) = explicit.map(str::trim).filter(|v| !v.is_empty()) {
        return (Some(s.to_string()), Some(s.to_string()));
    }
    for key in [
        "x-session-id",
        "x-session-affinity",
        "session_id",
        "session-id",
        "x-client-request-id",
    ] {
        if let Some(h) = headers
            .get(key)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return (Some(h.to_string()), Some(h.to_string()));
        }
    }
    if let Some(pck) = prompt_cache_key.map(str::trim).filter(|v| !v.is_empty()) {
        return (Some(pck.to_string()), Some(pck.to_string()));
    }
    // Derive a stable fingerprint from (system + first user message) so multi-turn
    // conversations from OpenAI/Anthropic clients automatically pin 1:1 to a Gemini Web tab.
    let Some(first) = first_user_text.filter(|v| !v.trim().is_empty()) else {
        return (None, None);
    };
    let mut hasher = DefaultHasher::new();
    system_text.hash(&mut hasher);
    first.hash(&mut hasher);
    (Some(format!("fp_{:016x}", hasher.finish())), None)
}

struct PreparedTurnPayload {
    full_prompt: String,
    delta_prompt: Option<String>,
    full_attachments: AttachmentBatch,
    delta_attachments: AttachmentBatch,
    last_user_plain_text: String,
    last_user_trace_preview: String,
    first_user_fingerprint_text: Option<String>,
}

fn format_trace_full_input(full_prompt: &str, attachments: &AttachmentBatch) -> String {
    if attachments.is_empty() {
        return full_prompt.to_string();
    }
    let summary = attachments.summary_line();
    if full_prompt.trim().is_empty() {
        summary
    } else {
        format!("{full_prompt}\n\n[Attachments] {summary}")
    }
}

fn map_multimodal_error_http(err: MultimodalError) -> Response {
    let status = StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::BAD_REQUEST);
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

fn build_first_user_fingerprint(
    text: &str,
    attachments: &AttachmentBatch,
    att_range: (usize, usize),
) -> Option<String> {
    let trimmed = text.trim();
    let att_fp = if att_range.1 > att_range.0 {
        attachments.slice_fingerprint(att_range.0, att_range.1)
    } else {
        String::new()
    };
    match (trimmed.is_empty(), att_fp.is_empty()) {
        (false, true) => Some(trimmed.to_string()),
        (true, false) => Some(format!("[att_fp:{att_fp}]")),
        (false, false) => Some(format!("{trimmed}\n[att_fp:{att_fp}]")),
        (true, true) => None,
    }
}

#[allow(dead_code)]
fn prepare_openai_turn_payload(
    tool_specs: &[ToolSpec],
    system_text: &str,
    non_sys_msgs: &[&OpenAiMessage],
) -> Result<PreparedTurnPayload, MultimodalError> {
    prepare_openai_turn_payload_with_choice(
        tool_specs,
        &ToolChoiceDirective::default(),
        system_text,
        non_sys_msgs,
    )
}

fn prepare_openai_turn_payload_with_choice(
    tool_specs: &[ToolSpec],
    tool_directive: &ToolChoiceDirective,
    system_text: &str,
    non_sys_msgs: &[&OpenAiMessage],
) -> Result<PreparedTurnPayload, MultimodalError> {
    let mut parsed_texts: Vec<String> = Vec::with_capacity(non_sys_msgs.len());
    let mut msg_att_ranges: Vec<(usize, usize)> = Vec::with_capacity(non_sys_msgs.len());
    let mut all_pending: Vec<PendingAttachment> = Vec::new();

    for msg in non_sys_msgs {
        let extracted = extract_openai_content(&msg.content)?;
        let start = all_pending.len();
        all_pending.extend(extracted.attachments);
        msg_att_ranges.push((start, all_pending.len()));
        parsed_texts.push(extracted.text);
    }

    let delta_start = if let Some(last) = non_sys_msgs.last() {
        if last.role == "tool" {
            non_sys_msgs
                .iter()
                .rposition(|m| m.role == "assistant")
                .map(|idx| idx + 1)
                .unwrap_or(non_sys_msgs.len().saturating_sub(1))
        } else {
            non_sys_msgs.len().saturating_sub(1)
        }
    } else {
        0
    };
    let delta_att_count: usize = msg_att_ranges
        .get(delta_start..)
        .unwrap_or(&[])
        .iter()
        .map(|(s, e)| e - s)
        .sum();

    let full_attachments = materialize_attachments(&all_pending)?;
    let delta_attachments = full_attachments.tail_subset(delta_att_count);

    let full_prompt = build_openai_full_prompt_with_choice(
        tool_specs,
        tool_directive,
        system_text,
        non_sys_msgs,
    );
    let delta_prompt = build_openai_delta_prompt(non_sys_msgs)
        .map(|d| decorate_delta_prompt_with_tool_choice(d, tool_specs, tool_directive));

    let last_user_plain_text = non_sys_msgs
        .iter()
        .enumerate()
        .rev()
        .find(|(_, m)| m.role == "user")
        .map(|(i, _)| parsed_texts[i].clone())
        .unwrap_or_default();

    let att_summary = if !delta_attachments.is_empty() {
        delta_attachments.summary_line()
    } else {
        full_attachments.summary_line()
    };
    let last_user_trace_preview = match (last_user_plain_text.trim().is_empty(), att_summary.is_empty()) {
        (false, true) => last_user_plain_text.clone(),
        (true, false) => att_summary.clone(),
        (false, false) => format!("{att_summary} {last_user_plain_text}"),
        (true, true) => String::new(),
    };

    let first_user_fingerprint_text = non_sys_msgs
        .iter()
        .enumerate()
        .find(|(_, m)| m.role == "user")
        .and_then(|(i, _)| {
            build_first_user_fingerprint(&parsed_texts[i], &full_attachments, msg_att_ranges[i])
        });

    Ok(PreparedTurnPayload {
        full_prompt,
        delta_prompt,
        full_attachments,
        delta_attachments,
        last_user_plain_text,
        last_user_trace_preview,
        first_user_fingerprint_text,
    })
}

#[allow(dead_code)]
fn prepare_anthropic_turn_payload(
    tool_specs: &[ToolSpec],
    system_text: &str,
    messages: &[AnthropicMessage],
) -> Result<PreparedTurnPayload, MultimodalError> {
    prepare_anthropic_turn_payload_with_choice(
        tool_specs,
        &ToolChoiceDirective::default(),
        system_text,
        messages,
    )
}

fn prepare_anthropic_turn_payload_with_choice(
    tool_specs: &[ToolSpec],
    tool_directive: &ToolChoiceDirective,
    system_text: &str,
    messages: &[AnthropicMessage],
) -> Result<PreparedTurnPayload, MultimodalError> {
    let mut parsed_texts: Vec<String> = Vec::with_capacity(messages.len());
    let mut msg_att_ranges: Vec<(usize, usize)> = Vec::with_capacity(messages.len());
    let mut all_pending: Vec<PendingAttachment> = Vec::new();

    for msg in messages {
        let extracted = extract_anthropic_content(&msg.content)?;
        let start = all_pending.len();
        all_pending.extend(extracted.attachments);
        msg_att_ranges.push((start, all_pending.len()));
        parsed_texts.push(extracted.text);
    }

    let delta_att_count = msg_att_ranges
        .last()
        .map(|(s, e)| e - s)
        .unwrap_or(0);
    let full_attachments = materialize_attachments(&all_pending)?;
    let delta_attachments = full_attachments.tail_subset(delta_att_count);

    let full_prompt = build_anthropic_full_prompt_with_choice(
        tool_specs,
        tool_directive,
        system_text,
        messages,
    );
    let delta_prompt = messages.last().map(|m| {
        let raw = extract_text_content(&m.content);
        let base = if m.role == "user" && !raw.contains("[Tool Result ") {
            raw
        } else {
            format_anthropic_message(m)
        };
        decorate_delta_prompt_with_tool_choice(base, tool_specs, tool_directive)
    });

    let last_user_plain_text = messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, m)| m.role == "user")
        .map(|(i, _)| parsed_texts[i].clone())
        .unwrap_or_default();

    let att_summary = if !delta_attachments.is_empty() {
        delta_attachments.summary_line()
    } else {
        full_attachments.summary_line()
    };
    let last_user_trace_preview = match (last_user_plain_text.trim().is_empty(), att_summary.is_empty()) {
        (false, true) => last_user_plain_text.clone(),
        (true, false) => att_summary.clone(),
        (false, false) => format!("{att_summary} {last_user_plain_text}"),
        (true, true) => String::new(),
    };

    let first_user_fingerprint_text = messages
        .iter()
        .enumerate()
        .find(|(_, m)| m.role == "user")
        .and_then(|(i, _)| {
            build_first_user_fingerprint(&parsed_texts[i], &full_attachments, msg_att_ranges[i])
        });

    Ok(PreparedTurnPayload {
        full_prompt,
        delta_prompt,
        full_attachments,
        delta_attachments,
        last_user_plain_text,
        last_user_trace_preview,
        first_user_fingerprint_text,
    })
}

fn map_bridge_error_http(err: BridgeError) -> Response {
    let status = match &err {
        BridgeError::QuotaExhausted { .. } | BridgeError::Blocked { .. } => {
            StatusCode::TOO_MANY_REQUESTS
        }
        BridgeError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
        BridgeError::Cancelled(_) => {
            StatusCode::from_u16(499).unwrap_or(StatusCode::BAD_REQUEST)
        }
        BridgeError::DriverUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        BridgeError::LoginRequired(_) => StatusCode::FORBIDDEN,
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

fn cap_text(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        return s.to_string();
    }
    let head_len = max_chars / 2;
    let tail_len = max_chars - head_len;
    let head: String = s.chars().take(head_len).collect();
    let tail: String = s.chars().skip(total - tail_len).collect();
    format!(
        "{head}\n\n... [truncated {} chars] ...\n\n{tail}",
        total - max_chars
    )
}

async fn console_page() -> Html<&'static str> {
    Html(include_str!("console.html"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::pool::compute_stream_delta;

    #[test]
    fn single_turn_user_prompt_omits_role_tag_even_with_system_or_tools() {
        let msg = OpenAiMessage {
            role: "user".to_string(),
            content: Value::String("Reply with exactly: SSE_OK".to_string()),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            function_call: None,
        };
        let plain = build_openai_full_prompt(&[], "", &[&msg]);
        assert_eq!(plain, "Reply with exactly: SSE_OK");
        assert!(!plain.contains("[USER]"));

        let with_sys = build_openai_full_prompt(&[], "Be concise.", &[&msg]);
        assert!(with_sys.contains("=== SYSTEM ==="));
        assert!(with_sys.ends_with("Reply with exactly: SSE_OK"));
        assert!(!with_sys.contains("[USER]"));

        let anth = AnthropicMessage {
            role: "user".to_string(),
            content: Value::String("Reply with exactly: CLAUDE_OK".to_string()),
        };
        let anth_sys = build_anthropic_full_prompt(&[], "System context", &[anth]);
        assert!(anth_sys.ends_with("Reply with exactly: CLAUDE_OK"));
        assert!(!anth_sys.contains("[USER]"));
    }

    #[test]
    fn multi_turn_prompt_keeps_role_headers_while_delta_is_clean() {
        let u1 = OpenAiMessage {
            role: "user".to_string(),
            content: Value::String("Hi".to_string()),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            function_call: None,
        };
        let a1 = OpenAiMessage {
            role: "assistant".to_string(),
            content: Value::String("Hello!".to_string()),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            function_call: None,
        };
        let u2 = OpenAiMessage {
            role: "user".to_string(),
            content: Value::String("Next question".to_string()),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            function_call: None,
        };
        let msgs = vec![&u1, &a1, &u2];
        let full = build_openai_full_prompt(&[], "", &msgs);
        assert!(full.contains("[USER]\nHi"));
        assert!(full.contains("[ASSISTANT]\nHello!"));
        assert_eq!(build_openai_delta_prompt(&msgs).as_deref(), Some("Next question"));
    }

    #[test]
    fn stream_delta_handles_utf8_and_markdown_rerender() {
        // Pure prefix growth
        assert_eq!(
            compute_stream_delta("你好", "你好，世界"),
            Some("，世界".to_string())
        );
        // Mid-stream Markdown `**` hydration into `<strong>` where raw asterisks disappear
        assert_eq!(
            compute_stream_delta("Result: **SSE_OK", "Result: SSE_OK done"),
            Some(" done".to_string())
        );
    }

    #[test]
    fn resolves_permission_mode_from_body_and_header() {
        let mut headers = HeaderMap::new();
        assert_eq!(resolve_permission_mode(&headers, None), None);
        assert_eq!(
            resolve_permission_mode(&headers, Some("bypass")),
            Some(PermissionMode::Bypass)
        );
        headers.insert("x-gemini-permission-mode", "fail-fast".parse().unwrap());
        assert_eq!(
            resolve_permission_mode(&headers, None),
            Some(PermissionMode::FailFast)
        );
        assert_eq!(
            resolve_permission_mode(&headers, Some("deny")),
            Some(PermissionMode::Deny)
        );
    }

    #[test]
    fn resolves_thinking_level_and_proto_enum() {
        use crate::web::pool::thinking_level_to_proto_enum;

        assert_eq!(thinking_level_to_proto_enum(None), 0);
        assert_eq!(thinking_level_to_proto_enum(Some("auto")), 0);
        assert_eq!(thinking_level_to_proto_enum(Some("low")), 1);
        assert_eq!(thinking_level_to_proto_enum(Some("medium")), 4);
        assert_eq!(thinking_level_to_proto_enum(Some("high")), 2);
        assert_eq!(thinking_level_to_proto_enum(Some("ultrathink")), 2);

        let mut headers = HeaderMap::new();
        assert_eq!(resolve_thinking_level(&headers, None, None), None);

        let anth_high = json!({ "type": "enabled", "budget_tokens": 16000 });
        assert_eq!(
            resolve_thinking_level(&headers, None, Some(&anth_high)).as_deref(),
            Some("high")
        );

        let anth_med = json!({ "type": "enabled", "budget_tokens": 8000 });
        assert_eq!(
            resolve_thinking_level(&headers, None, Some(&anth_med)).as_deref(),
            Some("medium")
        );

        headers.insert("x-gemini-thinking", "high".parse().unwrap());
        assert_eq!(
            resolve_thinking_level(&headers, None, None).as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_thinking_level(&headers, Some("low"), None).as_deref(),
            Some("low")
        );
    }

    #[test]
    fn resolves_pi_session_affinity_headers_and_prompt_cache_key() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-session-affinity",
            "01a297f2-80d9-76b6-821a-9a85b69d31c6".parse().unwrap(),
        );
        let (key, native) = resolve_session_identity(&headers, None, None, "sys", Some("hi"));
        assert_eq!(key.as_deref(), Some("01a297f2-80d9-76b6-821a-9a85b69d31c6"));
        assert_eq!(
            native.as_deref(),
            Some("01a297f2-80d9-76b6-821a-9a85b69d31c6")
        );

        let empty = HeaderMap::new();
        let (pck_key, pck_native) = resolve_session_identity(
            &empty,
            None,
            Some("pi-cache-uuid"),
            "sys",
            Some("hi"),
        );
        assert_eq!(pck_key.as_deref(), Some("pi-cache-uuid"));
        assert_eq!(pck_native.as_deref(), Some("pi-cache-uuid"));

        let (fp_key, fp_native) = resolve_session_identity(&empty, None, None, "sys", Some("hi"));
        assert!(fp_key.as_deref().unwrap().starts_with("fp_"));
        assert!(fp_native.is_none());
    }

    #[test]
    fn check_auth_enforces_bearer_and_x_api_key() {
        let empty = HeaderMap::new();
        assert!(check_auth(&empty, None).is_ok());
        assert!(check_auth(&empty, Some("")).is_ok());

        let err_resp = check_auth(&empty, Some("top-secret")).unwrap_err();
        assert_eq!(err_resp.status(), StatusCode::UNAUTHORIZED);

        let mut bearer_hdr = HeaderMap::new();
        bearer_hdr.insert("authorization", "Bearer top-secret".parse().unwrap());
        assert!(check_auth(&bearer_hdr, Some("top-secret")).is_ok());

        let mut xkey_hdr = HeaderMap::new();
        xkey_hdr.insert("x-api-key", "top-secret".parse().unwrap());
        assert!(check_auth(&xkey_hdr, Some("top-secret")).is_ok());

        let mut wrong_hdr = HeaderMap::new();
        wrong_hdr.insert("x-api-key", "wrong".parse().unwrap());
        assert_eq!(
            check_auth(&wrong_hdr, Some("top-secret")).unwrap_err().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn filter_traces_matches_protocol_status_model_and_keyword() {
        let sample = |id: &str, proto: &str, status: &str, model: &str, input: &str, err: Option<&str>| TraceEntry {
            id: id.to_string(),
            ts: 1700000000,
            protocol: proto.to_string(),
            model: model.to_string(),
            served_model: model.to_string(),
            effort: Some("high".to_string()),
            account: "u0".to_string(),
            tries: 1,
            input_tokens: 10,
            output_tokens: 20,
            session_key: Some("sess_1".to_string()),
            stream: true,
            used_incremental: false,
            used_standby_tab: false,
            task_mode_active: false,
            permission_mode: "bypass".to_string(),
            permissions_handled: Vec::new(),
            tool_calls_count: 0,
            ttft_ms: Some(120),
            duration_ms: 450,
            status: status.to_string(),
            error: err.map(str::to_string),
            input_preview: input.to_string(),
            output_preview: "ok output".to_string(),
            full_input: input.to_string(),
            full_output: "ok output".to_string(),
            replay_path: Some("/v1/chat/completions".to_string()),
            replay_body: Some(json!({ "model": model })),
            replay_truncated: false,
        };
        let entries = vec![
            sample("1", "openai", "ok", "gemini-4-neon", "hello world", None),
            sample("2", "anthropic", "error", "gemini-4-carbon", "fix bug", Some("timeout")),
            sample("3", "openai", "ok", "gemini-4-helium", "summarize doc", None),
        ];

        assert_eq!(filter_traces(&entries, &TraceFilterQuery::default()).len(), 3);

        let only_anth = filter_traces(
            &entries,
            &TraceFilterQuery {
                protocol: Some("anthropic".into()),
                ..Default::default()
            },
        );
        assert_eq!(only_anth.len(), 1);
        assert_eq!(only_anth[0].id, "2");

        let by_model_and_q = filter_traces(
            &entries,
            &TraceFilterQuery {
                protocol: Some("openai".into()),
                status: Some("ok".into()),
                model: Some("gemini-4-neon".into()),
                q: Some("HELLO".into()),
            },
        );
        assert_eq!(by_model_and_q.len(), 1);
        assert_eq!(by_model_and_q[0].id, "1");

        let by_err = filter_traces(
            &entries,
            &TraceFilterQuery {
                q: Some("timeout".into()),
                ..Default::default()
            },
        );
        assert_eq!(by_err.len(), 1);
        assert_eq!(by_err[0].id, "2");
    }

    #[test]
    fn builds_structured_replay_bodies_for_openai_and_anthropic() {
        let oa = OpenAiChatRequest {
            model: "gemini-4-neon".into(),
            messages: vec![OpenAiMessage {
                role: "user".into(),
                content: Value::String("ping".into()),
                name: None,
                tool_call_id: None,
                tool_calls: None,
                function_call: None,
            }],
            stream: true,
            tools: vec![json!({"type": "function"})],
            tool_choice: None,
            parallel_tool_calls: None,
            reasoning_effort: Some("high".into()),
            thinking_level: None,
            include_thoughts: None,
            include_reasoning: None,
            session_id: Some("s1".into()),
            prompt_cache_key: None,
            task_mode: Some(false),
            permission_mode: Some("bypass".into()),
            account_id: None,
        };
        let (oa_body, oa_trunc) = build_openai_replay_body(
            &oa,
            Some("high"),
            Some(true),
            Some(PermissionMode::Deny),
            Some("u1"),
        );
        assert!(!oa_trunc);
        assert_eq!(oa_body["model"], "gemini-4-neon");
        assert_eq!(oa_body["stream"], true);
        assert_eq!(oa_body["reasoning_effort"], "high");
        assert_eq!(oa_body["task_mode"], true);
        assert_eq!(oa_body["permission_mode"], "deny");
        assert_eq!(oa_body["account_id"], "u1");
        assert_eq!(oa_body["messages"][0]["content"], "ping");
        assert_eq!(oa_body["tools"].as_array().unwrap().len(), 1);

        let anth = AnthropicRequest {
            model: "gemini-4-carbon".into(),
            system: json!([{ "type": "text", "text": "be helpful" }]),
            messages: vec![AnthropicMessage {
                role: "user".into(),
                content: Value::String("claude ping".into()),
            }],
            stream: false,
            tools: Vec::new(),
            tool_choice: None,
            thinking: None,
            output_config: Some(json!({ "effort": "high" })),
            thinking_level: None,
            reasoning_effort: None,
            include_thoughts: None,
            task_mode: None,
            permission_mode: None,
            account_id: None,
        };
        let (anth_body, anth_trunc) = build_anthropic_replay_body(
            &anth,
            Some("high"),
            Some(false),
            Some(PermissionMode::FailFast),
            Some("u2"),
        );
        assert!(!anth_trunc);
        assert_eq!(anth_body["model"], "gemini-4-carbon");
        assert_eq!(anth_body["output_config"]["effort"], "high");
        assert_eq!(anth_body["thinking_level"], "high");
        assert_eq!(anth_body["permission_mode"], "fail_fast");
        assert_eq!(anth_body["account_id"], "u2");
        assert_eq!(anth_body["system"][0]["text"], "be helpful");
        assert_eq!(anth_body["messages"][0]["content"], "claude ping");

        // Oversized prompt sets replay_truncated = true
        let huge = "x".repeat(MAX_TRACE_BODY_CHARS + 50);
        let oa_huge = OpenAiChatRequest {
            model: "gemini-4-neon".into(),
            messages: vec![OpenAiMessage {
                role: "user".into(),
                content: Value::String(huge),
                name: None,
                tool_call_id: None,
                tool_calls: None,
                function_call: None,
            }],
            stream: false,
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
            reasoning_effort: None,
            thinking_level: None,
            include_thoughts: None,
            include_reasoning: None,
            session_id: None,
            prompt_cache_key: None,
            task_mode: None,
            permission_mode: None,
            account_id: None,
        };
        let (_, huge_trunc) = build_openai_replay_body(&oa_huge, None, None, None, None);
        assert!(huge_trunc);

        // Multimodal base64 payloads are redacted in replay_body and marked truncated
        let anth_b64 = AnthropicRequest {
            model: "gemini-4-neon".into(),
            system: Value::Null,
            messages: vec![AnthropicMessage {
                role: "user".into(),
                content: json!([
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "SECRET_B64_PAYLOAD" } }
                ]),
            }],
            stream: false,
            tools: Vec::new(),
            tool_choice: None,
            thinking: None,
            output_config: None,
            thinking_level: None,
            reasoning_effort: None,
            include_thoughts: None,
            task_mode: None,
            permission_mode: None,
            account_id: None,
        };
        let (anth_b64_body, anth_b64_trunc) = build_anthropic_replay_body(&anth_b64, None, None, None, None);
        assert!(anth_b64_trunc);
        assert!(!anth_b64_body.to_string().contains("SECRET_B64_PAYLOAD"));
    }

    #[test]
    fn openai_message_preserves_tool_calls_and_function_call_in_full_prompt() {
        let raw_req = json!({
            "model": "gemini-4-neon",
            "messages": [
                { "role": "system", "content": "You are a coding assistant." },
                { "role": "user", "content": "Inspect Cargo.toml" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call_read_1",
                            "type": "function",
                            "function": {
                                "name": "read",
                                "arguments": "{\"path\":\"Cargo.toml\"}"
                            }
                        }
                    ]
                },
                {
                    "role": "tool",
                    "name": "read",
                    "tool_call_id": "call_read_1",
                    "content": "[package]\nname = \"gemini-bridge\""
                },
                {
                    "role": "assistant",
                    "content": "Checking git status too.",
                    "function_call": {
                        "name": "bash",
                        "arguments": "{\"command\":\"git status\"}"
                    }
                }
            ]
        });

        let parsed: OpenAiChatRequest =
            serde_json::from_value(raw_req).expect("OpenAiChatRequest should deserialize tool_calls");
        let non_sys: Vec<&OpenAiMessage> = parsed
            .messages
            .iter()
            .filter(|m| m.role != "system")
            .collect();
        let full = build_openai_full_prompt(&[], "You are a coding assistant.", &non_sys);
        assert!(
            full.contains("[Assistant Tool Call read (call_read_1)] {\"path\":\"Cargo.toml\"}"),
            "expected assistant tool_calls preserved in full_prompt, got:\n{full}"
        );
        assert!(full.contains("[Tool Result read (call_read_1)]"));
        assert!(full.contains("Checking git status too."));
        assert!(full.contains("[Assistant Tool Call bash] {\"command\":\"git status\"}"));
    }

    #[test]
    fn resolves_include_thoughts_opt_in_correctly() {
        let empty = HeaderMap::new();
        assert!(!resolve_include_thoughts(&empty, None, None));
        assert!(resolve_include_thoughts(&empty, Some(true), None));
        assert!(!resolve_include_thoughts(
            &empty,
            Some(false),
            Some(&json!({"type": "enabled", "budget_tokens": 8000}))
        ));
        assert!(resolve_include_thoughts(
            &empty,
            None,
            Some(&json!({"type": "enabled", "budget_tokens": 4000}))
        ));
        assert!(resolve_include_thoughts(
            &empty,
            None,
            Some(&json!({"type": "adaptive"}))
        ));
        assert!(!resolve_include_thoughts(
            &empty,
            None,
            Some(&json!({"type": "disabled"}))
        ));

        let mut hdr = HeaderMap::new();
        hdr.insert("x-gemini-include-thoughts", "true".parse().unwrap());
        assert!(resolve_include_thoughts(&hdr, None, None));
        hdr.insert("x-gemini-include-thoughts", "0".parse().unwrap());
        assert!(!resolve_include_thoughts(
            &hdr,
            None,
            Some(&json!({"type": "enabled"}))
        ));
    }

    #[tokio::test]
    async fn sse_disconnect_cancels_and_aborts_background_turn_within_2s() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Case 1: graceful stop within grace period (simulates clicking Stop on page)
        let stop_clicked = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop_clicked);
        let (cancel_handle, mut cancel_token) = TurnCancelHandle::new();
        let mut graceful_worker = tokio::spawn(async move {
            cancel_token.cancelled().await;
            tokio::time::sleep(Duration::from_millis(60)).await;
            stop_flag.store(true, Ordering::SeqCst);
        });
        let t0 = Instant::now();
        let graceful = cancel_and_reap_turn(
            &cancel_handle,
            &mut graceful_worker,
            Duration::from_millis(SSE_DISCONNECT_GRACE_MS),
        )
        .await;
        assert!(graceful);
        assert!(stop_clicked.load(Ordering::SeqCst));
        assert!(t0.elapsed() < Duration::from_secs(2));

        // Case 2: hung worker ignoring cancel gets hard-aborted within 2s SLA
        let (cancel_handle2, _cancel_token2) = TurnCancelHandle::new();
        let mut hung_worker = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let t1 = Instant::now();
        let graceful2 = cancel_and_reap_turn(
            &cancel_handle2,
            &mut hung_worker,
            Duration::from_millis(250),
        )
        .await;
        assert!(!graceful2);
        assert!(t1.elapsed() < Duration::from_secs(2));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(hung_worker.is_finished());

        // Case 3: Real TCP client disconnect mid-SSE drops `item_rx` and cancels background worker within 2s
        let (cancel_done_tx, cancel_done_rx) = tokio::sync::oneshot::channel::<Duration>();
        let cancel_done_tx = Arc::new(Mutex::new(Some(cancel_done_tx)));
        let route_tx = Arc::clone(&cancel_done_tx);
        let sse_app = Router::new().route(
            "/test-sse",
            get(move || {
                let done_tx = Arc::clone(&route_tx);
                async move {
                    let (item_tx, item_rx) =
                        mpsc::unbounded_channel::<Result<TurnStreamItem, BridgeError>>();
                    let (c_handle, mut c_token) = TurnCancelHandle::new();
                    tokio::spawn(async move {
                        let mut worker = tokio::spawn(async move {
                            c_token.cancelled().await;
                        });
                        item_tx.closed().await;
                        let dt0 = Instant::now();
                        let _ = cancel_and_reap_turn(
                            &c_handle,
                            &mut worker,
                            Duration::from_millis(SSE_DISCONNECT_GRACE_MS),
                        )
                        .await;
                        if let Some(tx) = done_tx.lock().await.take() {
                            let _ = tx.send(dt0.elapsed());
                        }
                    });
                    build_openai_live_sse(
                        "chatcmpl-disc",
                        "gemini-4-neon",
                        None,
                        TurnStreamItem::TextDelta("first".into()),
                        item_rx,
                    )
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, sse_app).await;
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /test-sse HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut first_buf = [0u8; 512];
        let n = client.read(&mut first_buf).await.unwrap();
        assert!(n > 0);
        // Simulate abrupt client disconnect
        let disc_at = Instant::now();
        drop(client);

        let _reap_dur = tokio::time::timeout(Duration::from_secs(2), cancel_done_rx)
            .await
            .expect("SSE disconnect must trigger cancel within 2s")
            .expect("cancel signal sent");
        assert!(disc_at.elapsed() < Duration::from_secs(2));
        server.abort();
    }

    #[tokio::test]
    async fn sync_and_live_sse_responses_emit_optional_thoughts_for_openai_and_anthropic() {
        use axum::body::to_bytes;

        // OpenAI sync with thoughts
        let oa_sync = build_openai_sync_or_static_response(
            "chatcmpl-1",
            "gemini-4-neon",
            Some("high"),
            false,
            Some("Step 1: analyze".into()),
            "Final answer".into(),
            Vec::new(),
            10,
            5,
        );
        let oa_bytes = to_bytes(oa_sync.into_body(), usize::MAX).await.unwrap();
        let oa_json: Value = serde_json::from_slice(&oa_bytes).unwrap();
        assert_eq!(
            oa_json["choices"][0]["message"]["reasoning_content"],
            json!("Step 1: analyze")
        );
        assert_eq!(oa_json["choices"][0]["message"]["content"], json!("Final answer"));

        // OpenAI sync without thoughts omits reasoning_content
        let oa_plain = build_openai_sync_or_static_response(
            "chatcmpl-2",
            "gemini-4-neon",
            None,
            false,
            None,
            "Plain".into(),
            Vec::new(),
            10,
            5,
        );
        let oa_plain_bytes = to_bytes(oa_plain.into_body(), usize::MAX).await.unwrap();
        let oa_plain_json: Value = serde_json::from_slice(&oa_plain_bytes).unwrap();
        assert!(oa_plain_json["choices"][0]["message"]
            .get("reasoning_content")
            .is_none());

        // Anthropic sync with thoughts puts thinking block before text block
        let anth_sync = build_anthropic_sync_or_static_response(
            "msg_1",
            "gemini-4-neon",
            Some("high"),
            false,
            Some("Deep thought".into()),
            "Concise reply".into(),
            Vec::new(),
            10,
            5,
        );
        let anth_bytes = to_bytes(anth_sync.into_body(), usize::MAX).await.unwrap();
        let anth_json: Value = serde_json::from_slice(&anth_bytes).unwrap();
        assert_eq!(anth_json["content"][0]["type"], json!("thinking"));
        assert_eq!(anth_json["content"][0]["thinking"], json!("Deep thought"));
        assert!(
            anth_json["content"][0]["signature"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "Anthropic thinking block must include non-empty signature"
        );
        assert_eq!(anth_json["content"][1]["type"], json!("text"));
        assert_eq!(anth_json["content"][1]["text"], json!("Concise reply"));

        // Anthropic live SSE streams thinking block (index 0) -> text (index 1) -> late thinking (index 2) -> text (index 3)
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(Ok(TurnStreamItem::ThoughtDelta("Part A ".into()))).unwrap();
        tx.send(Ok(TurnStreamItem::TextDelta("Hello".into()))).unwrap();
        tx.send(Ok(TurnStreamItem::ThoughtDelta("Late thought ".into())))
            .unwrap();
        tx.send(Ok(TurnStreamItem::Completed {
            served_model: "gemini-4-neon".into(),
            served_effort: Some("high".into()),
            remaining_thoughts: "Tail thought".into(),
            remaining_text: " world".into(),
            tool_calls: Vec::new(),
            input_tokens: 12,
            output_tokens: 8,
        }))
        .unwrap();
        drop(tx);
        let sse_resp = build_anthropic_live_sse(
            "msg_live_1",
            "gemini-4-neon",
            Some("high"),
            TurnStreamItem::Meta {
                served_model: "gemini-4-neon".into(),
                served_effort: Some("high".into()),
            },
            rx,
        );
        let sse_text = String::from_utf8(
            to_bytes(sse_resp.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(sse_text.contains("\"type\":\"thinking\""), "sse_text:\n{sse_text}");
        assert!(sse_text.contains("\"type\":\"thinking_delta\""), "sse_text:\n{sse_text}");
        assert!(sse_text.contains("\"type\":\"signature_delta\""), "sse_text:\n{sse_text}");
        assert!(sse_text.contains("\"thinking\":\"Part A \""), "sse_text:\n{sse_text}");
        assert!(sse_text.contains("\"thinking\":\"Late thought \""), "sse_text:\n{sse_text}");
        assert!(sse_text.contains("\"thinking\":\"Tail thought\""), "sse_text:\n{sse_text}");
        assert!(sse_text.contains("\"type\":\"text_delta\""), "sse_text:\n{sse_text}");
        assert!(sse_text.contains("\"text\":\"Hello\""), "sse_text:\n{sse_text}");
        assert!(sse_text.contains("\"text\":\" world\""), "sse_text:\n{sse_text}");

        // Anthropic multi-turn history containing prior thinking + tool_use + tool_result skips thinking text
        let anth_hist_msgs = vec![
            AnthropicMessage {
                role: "user".into(),
                content: json!("Inspect Cargo.toml"),
            },
            AnthropicMessage {
                role: "assistant".into(),
                content: json!([
                    {"type": "thinking", "thinking": "secret internal thought", "signature": "gb_sig_123"},
                    {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "Cargo.toml"}}
                ]),
            },
            AnthropicMessage {
                role: "user".into(),
                content: json!([
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "[package]"}
                ]),
            },
        ];
        let anth_prompt = build_anthropic_full_prompt(&[], "", &anth_hist_msgs);
        assert!(!anth_prompt.contains("secret internal thought"));
        assert!(anth_prompt.contains("[Assistant Tool Call read (toolu_1)]"));
        assert!(anth_prompt.contains("[Tool Result toolu_1]"));

        // Stream hold trigger catches bare JSON `{` after prose prefix
        assert_eq!(
            find_tool_stream_hold_pos("Checking now. {\"tool_calls\":[]}"),
            Some("Checking now. ".len())
        );

        // OpenAI live SSE streams reasoning_content delta then content delta
        let (otx, orx) = mpsc::unbounded_channel();
        otx.send(Ok(TurnStreamItem::ThoughtDelta("Thinking...".into())))
            .unwrap();
        otx.send(Ok(TurnStreamItem::TextDelta("Answer".into())))
            .unwrap();
        otx.send(Ok(TurnStreamItem::Completed {
            served_model: "gemini-4-neon".into(),
            served_effort: None,
            remaining_thoughts: String::new(),
            remaining_text: String::new(),
            tool_calls: Vec::new(),
            input_tokens: 5,
            output_tokens: 3,
        }))
        .unwrap();
        drop(otx);
        let oa_sse = build_openai_live_sse(
            "chatcmpl_live_1",
            "gemini-4-neon",
            None,
            TurnStreamItem::Meta {
                served_model: "gemini-4-neon".into(),
                served_effort: None,
            },
            orx,
        );
        let oa_sse_text = String::from_utf8(
            to_bytes(oa_sse.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(oa_sse_text.contains("\"reasoning_content\":\"Thinking...\""));
        assert!(oa_sse_text.contains("\"content\":\"Answer\""));
        assert!(oa_sse_text.contains("[DONE]"));
    }

    #[tokio::test]
    async fn http_router_serves_count_tokens_and_cors_preflight_and_headers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let pool = WebPool::dummy_for_test();
        let usage = Arc::new(MagpieUsageWriter::new(false, None));
        let state = GatewayState::new(pool, usage, true, Some("test-secret".into()));
        let app = build_gateway_router(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let send_raw = |raw_req: String| async move {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream.write_all(raw_req.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            let mut buf = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf))
                .await
                .expect("HTTP response should finish within 5s")
                .unwrap();
            String::from_utf8_lossy(&buf).to_string()
        };

        // 1. OPTIONS preflight on /v1/messages/count_tokens returns 204 + CORS headers
        let preflight = send_raw(
            "OPTIONS /v1/messages/count_tokens HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://localhost:3000\r\nAccess-Control-Request-Method: POST\r\nAccess-Control-Request-Headers: x-api-key, content-type, anthropic-version\r\nConnection: close\r\n\r\n".to_string(),
        )
        .await;
        let preflight_low = preflight.to_ascii_lowercase();
        assert!(preflight.starts_with("HTTP/1.1 204"), "unexpected preflight:\n{preflight}");
        assert!(preflight_low.contains("access-control-allow-origin: *"));
        assert!(preflight_low.contains("access-control-allow-methods:"));
        assert!(preflight_low.contains("access-control-allow-headers: x-api-key, content-type, anthropic-version"));

        // 2. Unauthorized POST /v1/messages/count_tokens returns 401 AND still carries CORS headers
        let body = r#"{"model":"gemini-4-neon","system":"Be brief.","messages":[{"role":"user","content":"Hello world"}]}"#;
        let unauth = send_raw(format!(
            "POST /v1/messages/count_tokens HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        ))
        .await;
        assert!(unauth.starts_with("HTTP/1.1 401"), "unexpected unauth:\n{unauth}");
        assert!(unauth.to_ascii_lowercase().contains("access-control-allow-origin: *"));

        // 3. Authorized POST /v1/messages/count_tokens returns 200 with positive input_tokens + CORS
        let ok_resp = send_raw(format!(
            "POST /v1/messages/count_tokens HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: test-secret\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        ))
        .await;
        assert!(ok_resp.starts_with("HTTP/1.1 200"), "unexpected ok:\n{ok_resp}");
        assert!(ok_resp.to_ascii_lowercase().contains("access-control-allow-origin: *"));
        let json_part = ok_resp.split("\r\n\r\n").nth(1).unwrap_or("");
        let parsed: Value = serde_json::from_str(json_part).expect("count_tokens JSON");
        let tokens = parsed["input_tokens"].as_u64().unwrap_or(0);
        assert!(tokens > 0, "expected positive input_tokens, got {parsed}");

        // 4. Adding tools increases estimated input_tokens
        let body_with_tools = r#"{"model":"gemini-4-neon","system":"Be brief.","messages":[{"role":"user","content":"Hello world"}],"tools":[{"name":"bash","description":"Execute shell command","input_schema":{"type":"object","properties":{"command":{"type":"string"}}}}]}"#;
        let ok_tools = send_raw(format!(
            "POST /v1/messages/count_tokens HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-secret\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body_with_tools.len(),
            body_with_tools
        ))
        .await;
        let json_tools: Value =
            serde_json::from_str(ok_tools.split("\r\n\r\n").nth(1).unwrap_or("")).unwrap();
        assert!(json_tools["input_tokens"].as_u64().unwrap_or(0) > tokens);

        // 5. Pure text document block (no system, no text block) yields positive tokens and scales with body
        let pure_doc_short = r#"{"model":"claude-3-7-sonnet","messages":[{"role":"user","content":[{"type":"document","title":"pure.txt","source":{"type":"text","media_type":"text/plain","data":"pure text doc without prompt"}}]}]}"#;
        let pure_doc_long = format!(
            r#"{{"model":"claude-3-7-sonnet","messages":[{{"role":"user","content":[{{"type":"document","title":"pure.txt","source":{{"type":"text","media_type":"text/plain","data":"{}"}}}}]}}]}}"#,
            "pure text doc without prompt ".repeat(40)
        );
        let resp_short = send_raw(format!(
            "POST /v1/messages/count_tokens HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: test-secret\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            pure_doc_short.len(),
            pure_doc_short
        ))
        .await;
        let short_v: Value =
            serde_json::from_str(resp_short.split("\r\n\r\n").nth(1).unwrap_or("")).unwrap();
        let short_tokens = short_v["input_tokens"].as_u64().unwrap_or(0);
        assert!(short_tokens > 0, "pure document must not return 0 tokens: {short_v}");

        let resp_long = send_raw(format!(
            "POST /messages/count_tokens HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: test-secret\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            pure_doc_long.len(),
            pure_doc_long
        ))
        .await;
        let long_v: Value =
            serde_json::from_str(resp_long.split("\r\n\r\n").nth(1).unwrap_or("")).unwrap();
        let long_tokens = long_v["input_tokens"].as_u64().unwrap_or(0);
        assert!(
            long_tokens > short_tokens,
            "growing document text must increase tokens: short={short_tokens}, long={long_tokens}"
        );

        server.abort();
    }

    #[test]
    fn openai_multimodal_payload_splits_full_and_delta_and_redacts_trace() {
        const SAMPLE_PNG_B64: &str =
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        const SAMPLE_PDF_B64: &str = "JVBERi0xLjQKJSUlRU9GCg==";

        let u1 = OpenAiMessage {
            role: "user".to_string(),
            content: json!([
                { "type": "text", "text": "第一轮看图" },
                { "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{SAMPLE_PNG_B64}") } }
            ]),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            function_call: None,
        };
        let a1 = OpenAiMessage {
            role: "assistant".to_string(),
            content: Value::String("这是一张红色像素图".to_string()),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            function_call: None,
        };
        let u2 = OpenAiMessage {
            role: "user".to_string(),
            content: json!([
                { "type": "text", "text": "第二轮分析文档" },
                { "type": "file", "file": { "filename": "spec.pdf", "file_data": format!("data:application/pdf;base64,{SAMPLE_PDF_B64}") } }
            ]),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            function_call: None,
        };
        let msgs = vec![&u1, &a1, &u2];
        let prepared = prepare_openai_turn_payload(&[], "", &msgs).unwrap();
        assert_eq!(prepared.full_attachments.len(), 2);
        assert_eq!(prepared.delta_attachments.len(), 1);
        assert_eq!(prepared.delta_attachments.items[0].mime_type, "application/pdf");
        assert!(prepared.delta_attachments.items[0].filename.ends_with("_spec.pdf"));

        let trace_full = format_trace_full_input(&prepared.full_prompt, &prepared.full_attachments);
        assert!(trace_full.contains("[Attachments]"));
        assert!(!trace_full.contains(SAMPLE_PNG_B64));
        assert!(!trace_full.contains(SAMPLE_PDF_B64));
        assert!(prepared.last_user_trace_preview.contains("spec.pdf"));
        assert!(!prepared.last_user_trace_preview.contains(SAMPLE_PDF_B64));

        let temp_dir = prepared.full_attachments.dir_path().unwrap().to_path_buf();
        assert!(temp_dir.exists());
        drop(prepared);
        assert!(!temp_dir.exists());

        // Pure-attachment single-turn without user text still produces stable fingerprint
        let pure_img = OpenAiMessage {
            role: "user".to_string(),
            content: json!([
                { "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{SAMPLE_PNG_B64}") } }
            ]),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            function_call: None,
        };
        let pure = prepare_openai_turn_payload(&[], "", &[&pure_img]).unwrap();
        assert_eq!(pure.delta_attachments.len(), 1);
        assert!(pure.first_user_fingerprint_text.is_some());
        assert!(!pure.last_user_trace_preview.is_empty());

        // Turn 2 adding a PDF must preserve the exact same implicit session fingerprint (no re-upload of turn 1 image)
        let pure_turn2 = prepare_openai_turn_payload(&[], "", &[&pure_img, &a1, &u2]).unwrap();
        assert_eq!(
            pure.first_user_fingerprint_text,
            pure_turn2.first_user_fingerprint_text,
            "implicit session key must stay stable across turns when later turns add attachments"
        );
        let empty_hdrs = HeaderMap::new();
        let (sk1, _) = resolve_session_identity(&empty_hdrs, None, None, "", pure.first_user_fingerprint_text.as_deref());
        let (sk2, _) = resolve_session_identity(&empty_hdrs, None, None, "", pure_turn2.first_user_fingerprint_text.as_deref());
        assert_eq!(sk1, sk2);

        // Two distinct pure-image conversations with identical byte size must NOT collide on session key
        const SAMPLE_PNG_B64_ALT: &str =
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let pure_img_alt = OpenAiMessage {
            role: "user".to_string(),
            content: json!([
                { "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{SAMPLE_PNG_B64_ALT}") } }
            ]),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            function_call: None,
        };
        let pure_alt = prepare_openai_turn_payload(&[], "", &[&pure_img_alt]).unwrap();
        let (sk_alt, _) = resolve_session_identity(&empty_hdrs, None, None, "", pure_alt.first_user_fingerprint_text.as_deref());
        assert_ne!(sk1, sk_alt, "distinct pure-image conversations must not share the same session key");
    }

    #[test]
    fn anthropic_multimodal_payload_handles_image_document_and_nested_tool_result() {
        const SAMPLE_PNG_B64: &str =
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        const SAMPLE_JPEG_B64: &str = "/9j/4AAQSkZJRg==";

        let messages = vec![
            AnthropicMessage {
                role: "user".to_string(),
                content: json!([
                    { "type": "text", "text": "先看这张 JPG" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": SAMPLE_JPEG_B64 } }
                ]),
            },
            AnthropicMessage {
                role: "assistant".to_string(),
                content: json!([
                    { "type": "tool_use", "id": "toolu_01", "name": "capture", "input": {} }
                ]),
            },
            AnthropicMessage {
                role: "user".to_string(),
                content: json!([
                    { "type": "document", "title": "log.txt", "source": { "type": "text", "media_type": "text/plain", "data": "error line 42" } },
                    { "type": "tool_result", "tool_use_id": "toolu_01", "content": [
                        { "type": "text", "text": "captured screen" },
                        { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": SAMPLE_PNG_B64 } }
                    ]}
                ]),
            },
        ];

        let prepared = prepare_anthropic_turn_payload(&[], "system", &messages).unwrap();
        assert_eq!(prepared.full_attachments.len(), 3);
        assert_eq!(prepared.delta_attachments.len(), 2);
        assert_eq!(prepared.delta_attachments.items[0].mime_type, "text/plain");
        assert_eq!(prepared.delta_attachments.items[1].mime_type, "image/png");
        let trace_full = format_trace_full_input(&prepared.full_prompt, &prepared.full_attachments);
        assert!(!trace_full.contains(SAMPLE_JPEG_B64));
        assert!(!trace_full.contains(SAMPLE_PNG_B64));

        let temp_dir = prepared.full_attachments.dir_path().unwrap().to_path_buf();
        assert!(temp_dir.exists());
        drop(prepared);
        assert!(!temp_dir.exists());

        // Implicit session key stability for Anthropic pure-attachment first turn + second turn adding document
        let pure_anth_t1 = vec![AnthropicMessage {
            role: "user".to_string(),
            content: json!([
                { "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": SAMPLE_JPEG_B64 } }
            ]),
        }];
        let pure_anth_t2 = vec![
            AnthropicMessage {
                role: "user".to_string(),
                content: json!([
                    { "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": SAMPLE_JPEG_B64 } }
                ]),
            },
            AnthropicMessage {
                role: "assistant".to_string(),
                content: Value::String("ok".to_string()),
            },
            AnthropicMessage {
                role: "user".to_string(),
                content: json!([
                    { "type": "document", "title": "extra.txt", "source": { "type": "text", "media_type": "text/plain", "data": "more" } }
                ]),
            },
        ];
        let p1 = prepare_anthropic_turn_payload(&[], "system", &pure_anth_t1).unwrap();
        let p2 = prepare_anthropic_turn_payload(&[], "system", &pure_anth_t2).unwrap();
        assert_eq!(p1.first_user_fingerprint_text, p2.first_user_fingerprint_text);
        assert_eq!(p2.delta_attachments.len(), 1);

        // Cold-start recovery (e.g. gateway restart or account relay): when turn 2 is text-only follow-up
        // after an image turn, full_attachments preserves turn 1's image while delta_attachments is empty (hot turn skips re-upload)
        let follow_up_anth = vec![
            AnthropicMessage {
                role: "user".to_string(),
                content: json!([
                    { "type": "text", "text": "看这张图" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": SAMPLE_JPEG_B64 } }
                ]),
            },
            AnthropicMessage {
                role: "assistant".to_string(),
                content: Value::String("已看到图片".to_string()),
            },
            AnthropicMessage {
                role: "user".to_string(),
                content: Value::String("请放大描述右上角细节".to_string()),
            },
        ];
        let cold_vs_hot = prepare_anthropic_turn_payload(&[], "", &follow_up_anth).unwrap();
        assert_eq!(cold_vs_hot.full_attachments.len(), 1);
        assert_eq!(cold_vs_hot.delta_attachments.len(), 0);
    }

    async fn send_raw_http_post(addr: SocketAddr, path: &str, body: &str) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw).to_string();
        let status = text
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let body_part = text
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_string())
            .unwrap_or_default();
        (status, body_part)
    }

    #[tokio::test]
    async fn gateway_http_routes_enforce_multimodal_validation_and_64mb_body_limit() {
        let pool = WebPool::new_offline_for_test(crate::web::pool::WebPoolConfig::default());
        let usage = Arc::new(MagpieUsageWriter::new(false, None));
        let state = GatewayState::new(pool, usage, true, None);
        let app = build_gateway_router(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. OpenAI external URL must be rejected with 400 EXTERNAL_URL_NOT_SUPPORTED
        let oai_ext = json!({
            "model": "gemini-web-auto",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": { "url": "https://example.com/pic.png" } }
                ]
            }]
        })
        .to_string();
        let (st, body) = send_raw_http_post(addr, "/v1/chat/completions", &oai_ext).await;
        assert_eq!(st, 400);
        assert!(body.contains("EXTERNAL_URL_NOT_SUPPORTED"), "body={body}");

        // 2. Anthropic source.type="url" must be rejected with 400 EXTERNAL_URL_NOT_SUPPORTED
        let anth_ext = json!({
            "model": "gemini-web-auto",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "image", "source": { "type": "url", "url": "https://example.com/pic.png" } }
                ]
            }]
        })
        .to_string();
        let (st, body) = send_raw_http_post(addr, "/v1/messages", &anth_ext).await;
        assert_eq!(st, 400);
        assert!(body.contains("EXTERNAL_URL_NOT_SUPPORTED"), "body={body}");

        // 3. Large >2MB body (3.2MB base64 payload) passes Axum 64MB limit and hits application-level magic-byte validation (400 INVALID_FILE_CONTENT, NOT Axum default 2MB 413)
        let big_fake_png_b64 = "AAAA".repeat(800_000); // 3.2 MB base64 string (> Axum default 2MB)
        let big_oai = json!({
            "model": "gemini-web-auto",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{big_fake_png_b64}") } }
                ]
            }]
        })
        .to_string();
        let (st, body) = send_raw_http_post(addr, "/v1/chat/completions", &big_oai).await;
        assert_eq!(st, 400, "expected 400 from app magic validation, got {st}: {body}");
        assert!(body.contains("INVALID_FILE_CONTENT"), "body={body}");

        // 4. Single document >20MB passes Axum 64MB limit and returns application-level 413 ATTACHMENT_TOO_LARGE
        let over_20mb_txt = "X".repeat(20 * 1024 * 1024 + 64);
        let over_anth = json!({
            "model": "gemini-web-auto",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "document", "title": "huge.txt", "source": { "type": "text", "media_type": "text/plain", "data": over_20mb_txt } }
                ]
            }]
        })
        .to_string();
        let (st, body) = send_raw_http_post(addr, "/v1/messages", &over_anth).await;
        assert_eq!(st, 413, "expected 413 from app limit, got {st}: {body}");
        assert!(body.contains("ATTACHMENT_TOO_LARGE"), "body={body}");

        server.abort();
    }

    #[tokio::test]
    async fn default_no_apikey_gateway_blocks_untrusted_cross_origin_management_api() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let pool = WebPool::dummy_for_test();
        let usage = Arc::new(MagpieUsageWriter::new(false, None));
        // Default launch: NO API key configured!
        let state = GatewayState::new(pool, usage, true, None);
        let app = build_gateway_router(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let send_raw = |raw_req: String| async move {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream.write_all(raw_req.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            let mut buf = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf))
                .await
                .expect("HTTP response within 5s")
                .unwrap();
            String::from_utf8_lossy(&buf).to_string()
        };

        // 1. Untrusted Origin on GET /api/traces -> 403 Forbidden, NO Access-Control-Allow-Origin
        let evil_get = send_raw(format!(
            "GET /api/traces HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n",
            addr.port()
        ))
        .await;
        assert!(evil_get.starts_with("HTTP/1.1 403"), "expected 403, got:\n{evil_get}");
        assert!(!evil_get.to_ascii_lowercase().contains("access-control-allow-origin"));

        // 2. Untrusted Origin on POST /api/permissions/mode -> 403 Forbidden (blocks simple CSRF too)
        let perm_body = r#"{"mode":"deny"}"#;
        let evil_post = send_raw(format!(
            "POST /api/permissions/mode HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            addr.port(),
            perm_body.len(),
            perm_body
        ))
        .await;
        assert!(evil_post.starts_with("HTTP/1.1 403"), "expected 403, got:\n{evil_post}");
        assert!(!evil_post.to_ascii_lowercase().contains("access-control-allow-origin"));

        // 3. Untrusted Origin on OPTIONS /api/permissions/mode -> 403 Forbidden
        let evil_opt = send_raw(format!(
            "OPTIONS /api/permissions/mode HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nAccess-Control-Request-Method: POST\r\nConnection: close\r\n\r\n",
            addr.port()
        ))
        .await;
        assert!(evil_opt.starts_with("HTTP/1.1 403"), "expected 403, got:\n{evil_opt}");
        assert!(!evil_opt.to_ascii_lowercase().contains("access-control-allow-origin"));

        // 4. Local non-browser caller (no Origin) still accesses /api/permissions and confirms mode unchanged ("bypass")
        let local_perm = send_raw(format!(
            "GET /api/permissions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            addr.port()
        ))
        .await;
        assert!(local_perm.starts_with("HTTP/1.1 200"), "local /api/permissions failed:\n{local_perm}");
        assert!(local_perm.contains("\"permission_mode\":\"bypass\""));
        assert!(!local_perm.to_ascii_lowercase().contains("access-control-allow-origin: *"));

        // 5. Same-origin console & Tauri harness Origin are allowed on /api/status (echoed origin, never *)
        let tauri_resp = send_raw(format!(
            "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: http://tauri.localhost\r\nConnection: close\r\n\r\n",
            addr.port()
        ))
        .await;
        assert!(tauri_resp.starts_with("HTTP/1.1 200"));
        assert!(tauri_resp.to_ascii_lowercase().contains("access-control-allow-origin: http://tauri.localhost"));

        // 6. Protocol endpoints still allow cross-origin browser SDKs with wildcard CORS
        let proto_opt = send_raw(format!(
            "OPTIONS /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://app.example\r\nAccess-Control-Request-Method: POST\r\nConnection: close\r\n\r\n",
            addr.port()
        ))
        .await;
        assert!(proto_opt.starts_with("HTTP/1.1 204"));
        assert!(proto_opt.to_ascii_lowercase().contains("access-control-allow-origin: *"));

        // 7. Public /health allows cross-origin liveness checks WITHOUT leaking local management info
        let health_resp = send_raw(format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n",
            addr.port()
        ))
        .await;
        assert!(health_resp.starts_with("HTTP/1.1 200"));
        assert!(health_resp.to_ascii_lowercase().contains("access-control-allow-origin: *"));
        let health_json: Value =
            serde_json::from_str(health_resp.split("\r\n\r\n").nth(1).unwrap_or("")).unwrap();
        assert_eq!(health_json["status"], json!("ok"));
        assert!(health_json.get("stats").is_none());
        assert!(health_json.get("pi_integration").is_none());
        assert!(health_json.get("magpie_usage").is_none());
        assert!(health_json.get("models").is_none());

        server.abort();
    }

    #[tokio::test]
    async fn multi_account_strategy_patrol_alerts_and_auth_api_work_end_to_end() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = std::env::temp_dir().join(format!("gb_gw_p4_{}", Uuid::new_v4().simple()));
        let accounts_path = dir.join("accounts.json");

        let mut pool_cfg = crate::web::pool::WebPoolConfig::default();
        pool_cfg.accounts_path = Some(accounts_path.clone());
        pool_cfg.initial_authusers = vec![0, 1];
        let pool = WebPool::new_offline_for_test(pool_cfg);
        let magpie = Arc::new(MagpieUsageWriter::new(false, None));
        let state = GatewayState::new(
            Arc::clone(&pool),
            magpie,
            true,
            Some("secret-p4-key".to_string()),
        );
        let app = build_gateway_router(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        async fn send_http(
            addr: SocketAddr,
            method: &str,
            path: &str,
            auth: Option<&str>,
            body: Option<&str>,
        ) -> (String, Value) {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let payload = body.unwrap_or("");
            let auth_hdr = match auth {
                Some(h) => format!("{h}\r\n"),
                None => String::new(),
            };
            let content_hdr = if body.is_some() {
                format!(
                    "Content-Type: application/json\r\nContent-Length: {}\r\n",
                    payload.len()
                )
            } else {
                String::new()
            };
            let req = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{auth_hdr}{content_hdr}Connection: close\r\n\r\n{payload}",
                addr.port()
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf))
                .await
                .expect("HTTP response within 5s")
                .unwrap();
            let raw = String::from_utf8_lossy(&buf).to_string();
            let status_line = raw.lines().next().unwrap_or("").to_string();
            let json_body: Value = raw
                .split("\r\n\r\n")
                .nth(1)
                .and_then(|b| serde_json::from_str(b).ok())
                .unwrap_or(Value::Null);
            (status_line, json_body)
        }

        // 1. Auth enforcement: all new endpoints reject missing / wrong API key with 401
        for (m, p, b) in [
            ("GET", "/api/accounts/strategy", None),
            ("POST", "/api/accounts/strategy", Some(r#"{"strategy":"load_balance"}"#)),
            ("GET", "/api/quota/patrol", None),
            ("POST", "/api/quota/patrol", Some(r#"{"enabled":true}"#)),
            ("POST", "/api/quota/patrol/run", Some(r#"{}"#)),
            ("POST", "/api/quota/alerts/ack", Some(r#"{}"#)),
        ] {
            let (st_no, _) = send_http(addr, m, p, None, b).await;
            assert!(st_no.starts_with("HTTP/1.1 401"), "{m} {p} without key -> {st_no}");
            let (st_bad, _) = send_http(addr, m, p, Some("Authorization: Bearer wrong"), b).await;
            assert!(st_bad.starts_with("HTTP/1.1 401"), "{m} {p} wrong key -> {st_bad}");
        }

        let bearer = Some("Authorization: Bearer secret-p4-key");
        let xkey = Some("x-api-key: secret-p4-key");

        // 2. Strategy validation & switching
        let (st_bad_strat, _) = send_http(
            addr,
            "POST",
            "/api/accounts/strategy",
            bearer,
            Some(r#"{"strategy":"invalid_mode"}"#),
        )
        .await;
        assert!(st_bad_strat.starts_with("HTTP/1.1 400"));

        let (st_bad_route, _) = send_http(
            addr,
            "POST",
            "/api/accounts/strategy",
            bearer,
            Some(r#"{"strategy":"model_routing","model_routes":{"gemini-4-carbon":"u99"}}"#),
        )
        .await;
        assert!(st_bad_route.starts_with("HTTP/1.1 400"));

        let (st_mr, mr_json) = send_http(
            addr,
            "POST",
            "/api/accounts/strategy",
            xkey,
            Some(r#"{"strategy":"model_routing","auto_relay":true,"model_routes":{"gemini-4-carbon":"u1"}}"#),
        )
        .await;
        assert!(st_mr.starts_with("HTTP/1.1 200"));
        assert_eq!(mr_json["strategy"], json!("model_routing"));
        assert_eq!(mr_json["model_routes"]["gemini-4-carbon"], json!("u1"));

        // 3. Patrol config validation, update & silent run
        let (st_bad_int, _) = send_http(
            addr,
            "POST",
            "/api/quota/patrol",
            bearer,
            Some(r#"{"enabled":true,"interval_secs":15}"#),
        )
        .await;
        assert!(st_bad_int.starts_with("HTTP/1.1 400"));

        let (st_patrol, patrol_json) = send_http(
            addr,
            "POST",
            "/api/quota/patrol",
            bearer,
            Some(r#"{"enabled":true,"interval_secs":300,"only_when_idle":true}"#),
        )
        .await;
        assert!(st_patrol.starts_with("HTTP/1.1 200"));
        assert_eq!(patrol_json["patrol"]["enabled"], json!(true));
        assert_eq!(patrol_json["patrol"]["interval_secs"], json!(300));

        // Silent patrol run with no idle tabs in headed offline mode skips cleanly without flashing
        let (st_run, run_json) =
            send_http(addr, "POST", "/api/quota/patrol/run", xkey, Some(r#"{}"#)).await;
        assert!(st_run.starts_with("HTTP/1.1 200"));
        assert_eq!(run_json["outcome"], json!("skipped_no_idle_tab"));

        // 4. Exhaustion alerts & ack + /api/accounts + /api/status reflection
        let _ = pool.accounts_manager().mark_quota_exhausted(
            "u0",
            "gemini-4-carbon",
            "limit reached",
            Some("预计 19:00 重置".into()),
            1800,
        );
        let (st_acc, acc_json) = send_http(addr, "GET", "/api/accounts", bearer, None).await;
        assert!(st_acc.starts_with("HTTP/1.1 200"));
        assert_eq!(acc_json["strategy"], json!("model_routing"));
        assert_eq!(acc_json["patrol"]["enabled"], json!(true));
        assert!(acc_json["alerts"].as_array().is_some_and(|a| !a.is_empty()));

        let (st_ack, ack_json) =
            send_http(addr, "POST", "/api/quota/alerts/ack", bearer, Some(r#"{}"#)).await;
        assert!(st_ack.starts_with("HTTP/1.1 200"));
        assert!(ack_json["acknowledged_count"].as_u64().unwrap_or(0) >= 1);
        assert_eq!(ack_json["patrol"]["unacknowledged_alert_count"], json!(0));

        let (st_status, status_json) = send_http(addr, "GET", "/api/status", None, None).await;
        assert!(st_status.starts_with("HTTP/1.1 200"));
        assert_eq!(status_json["stats"]["scheduling_strategy"], json!("model_routing"));
        assert_eq!(status_json["stats"]["patrol_enabled"], json!(true));
        assert_eq!(status_json["stats"]["patrol_interval_secs"], json!(300));
        assert_eq!(status_json["stats"]["quota_alert_count"], json!(0));

        server.abort();

        // 5. Simulate restart and verify persisted strategy, patrol & exhausted_models survive
        let mut restart_cfg = crate::web::pool::WebPoolConfig::default();
        restart_cfg.accounts_path = Some(accounts_path.clone());
        let restarted = WebPool::new_offline_for_test(restart_cfg);
        assert_eq!(
            restarted.accounts_manager().strategy(),
            SchedulingStrategy::ModelRouting
        );
        assert_eq!(
            restarted
                .accounts_manager()
                .model_routes()
                .get("gemini-4-carbon")
                .map(String::as_str),
            Some("u1")
        );
        assert!(restarted.accounts_manager().patrol_config().enabled);
        let u0_snap = restarted
            .accounts_manager()
            .list_snapshots()
            .into_iter()
            .find(|a| a.id == "u0")
            .unwrap();
        assert_eq!(u0_snap.exhausted_models, vec!["gemini-4-carbon".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
