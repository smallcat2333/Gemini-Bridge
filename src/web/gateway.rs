use crate::error::BridgeError;
use crate::protocol::now_unix_ts;
use crate::web::accounts::AccountConfig;
use crate::web::magpie_usage::{
    infer_harness_from_headers, MagpieUsageRecord, MagpieUsageWriter,
};
use crate::web::permissions::{PermissionAuditEntry, PermissionDecision, PermissionMode};
use crate::web::pi_config::{
    inspect_claude_code, inspect_pi_provider, install_claude_code, install_pi_provider,
};
use crate::web::pool::{TurnRequest, WebPool, SUPPORTED_MODELS};
use crate::web::tool_bridge::{
    build_tool_bridge_instructions, extract_tool_calls_with_specs, maybe_generate_local_title,
    ParsedToolCall, ToolSpec, DEFAULT_FALLBACK_TOOL_TIMEOUT_SECS,
};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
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
use tokio::sync::{mpsc, Mutex};
use tracing::info;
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

pub async fn run_gateway_server(
    host: &str,
    port: u16,
    state: GatewayState,
) -> Result<(), BridgeError> {
    let app = Router::new()
        .route("/", get(console_page))
        .route("/health", get(health_handler))
        .route("/api/status", get(health_handler))
        .route("/api/browser/open", post(open_browser_handler))
        .route("/api/accounts", get(list_accounts_handler).post(upsert_account_handler))
        .route("/api/accounts/:id", delete(delete_account_handler))
        .route("/api/accounts/switch", post(switch_account_handler))
        .route("/api/accounts/discover", post(discover_accounts_handler))
        .route("/api/accounts/add-login", post(add_account_login_handler))
        .route("/api/accounts/reset-quota", post(reset_quota_handler))
        .route("/api/accounts/relay", post(set_relay_handler))
        .route("/api/quota", get(get_quota_handler))
        .route("/api/quota/check", post(check_quota_handler))
        .route("/api/permissions", get(list_permissions_handler))
        .route("/api/permissions/mode", post(set_permission_mode_handler))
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
    Json(json!({
        "accounts": accounts,
        "active_account_id": active.id,
        "active_account_display": active.display_name,
        "auto_relay": mgr.auto_relay_enabled(),
        "relay_count": mgr.relay_count(),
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
    let pending = broker.list_pending().await;
    let audit = broker.list_audit().await;
    Json(json!({
        "status": "ok",
        "permission_mode": broker.current_mode().as_str(),
        "auto_approved_total": broker.auto_approved_total.load(std::sync::atomic::Ordering::Relaxed),
        "auto_skipped_total": broker.auto_skipped_total.load(std::sync::atomic::Ordering::Relaxed),
        "pending": pending,
        "audit": audit,
        "ts": now_unix_ts()
    }))
    .into_response()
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
struct DecidePermissionBody {
    decision: String,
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
    let accepted = state
        .pool
        .permission_broker()
        .submit_projected_decision(&id, dec)
        .await;
    if accepted {
        Json(json!({ "status": "ok", "id": id, "decision": dec.as_str() })).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "message": format!("Pending permission '{}' not found or already resolved", id) } })),
        )
            .into_response()
    }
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
    TextDelta(String),
    Completed {
        served_model: String,
        served_effort: Option<String>,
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
        BridgeError::DriverUnavailable(_) => 503,
        BridgeError::LoginRequired(_) => 403,
        _ => 502,
    }
}

fn cap_json_value_tracked(v: &Value, max_str_chars: usize) -> (Value, bool) {
    match v {
        Value::String(s) => {
            if s.chars().count() > max_str_chars {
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
            let mut truncated = false;
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, val) in map {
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
    if let Some(eff) = resolved_thinking
        .or(req.thinking_level.as_deref())
        .or(req.reasoning_effort.as_deref())
    {
        obj.insert("reasoning_effort".to_string(), Value::String(eff.to_string()));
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

#[allow(clippy::too_many_arguments)]
fn spawn_streaming_turn(
    state: GatewayState,
    protocol: &'static str,
    response_id: String,
    native_session: Option<String>,
    turn_req: TurnRequest,
    tool_specs: Vec<ToolSpec>,
    last_user_text: String,
    harness: String,
    user_agent: Option<String>,
    replay_path: Option<String>,
    replay_body: Option<Value>,
    replay_truncated: bool,
) -> mpsc::UnboundedReceiver<Result<TurnStreamItem, BridgeError>> {
    let has_tools = !tool_specs.is_empty();
    let (item_tx, item_rx) = mpsc::unbounded_channel::<Result<TurnStreamItem, BridgeError>>();
    let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<String>();
    let (meta_tx, mut meta_rx) = mpsc::unbounded_channel::<(String, Option<String>)>();

    let trace_model = turn_req.model.clone();
    let trace_session = turn_req.session_key.clone();
    let trace_effort = turn_req
        .thinking_level
        .clone()
        .or_else(|| state.pool.default_thinking_level());
    let trace_perm_mode = turn_req.permission_mode.map(|m| m.as_str().to_string());
    let full_input_trace = cap_text(&turn_req.full_prompt, MAX_TRACE_BODY_CHARS);

    tokio::spawn(async move {
        let started = Instant::now();
        let pool = Arc::clone(&state.pool);
        let mut turn_handle = tokio::spawn(async move {
            pool.execute_turn_with_stream_and_meta(turn_req, Some(raw_tx), Some(meta_tx))
                .await
        });

        let mut accumulated = String::new();
        let mut streamed_prose = String::new();
        let mut hold_for_tool_fence = false;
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
            if let Some(backtick_pos) = unstreamed.find('`') {
                if backtick_pos > 0 {
                    let safe = unstreamed[..backtick_pos].to_string();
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
        let mut raw_closed = false;
        let turn_res = loop {
            tokio::select! {
                biased;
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
                    extract_tool_calls_with_specs(
                        &resp.content,
                        &tool_specs,
                        DEFAULT_FALLBACK_TOOL_TIMEOUT_SECS,
                    )
                } else {
                    (resp.content.clone(), Vec::new())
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
    reasoning_effort: Option<String>,
    #[serde(default)]
    thinking_level: Option<String>,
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

    let last_user_text = req
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(|m| extract_text_content(&m.content))
        .unwrap_or_default();

    // Fast-path local title generation without consuming Gemini Web quota.
    if let Some(local_title) = maybe_generate_local_title(&system_text, &last_user_text) {
        return build_openai_sync_or_static_response(
            &response_id,
            &req.model,
            None,
            req.stream,
            local_title,
            Vec::new(),
            0,
            0,
        );
    }

    let tool_specs = if state.tool_bridge_enabled {
        parse_openai_tools(&req.tools)
    } else {
        Vec::new()
    };

    let non_sys_msgs: Vec<&OpenAiMessage> = req
        .messages
        .iter()
        .filter(|m| m.role != "system" && m.role != "developer")
        .collect();

    let full_prompt = build_openai_full_prompt(&tool_specs, &system_text, &non_sys_msgs);
    let full_input_trace = cap_text(&full_prompt, MAX_TRACE_BODY_CHARS);
    let replay_path = Some("/v1/chat/completions".to_string());

    let delta_prompt = build_openai_delta_prompt(&non_sys_msgs);
    let (session_key, native_session) = resolve_session_identity(
        &headers,
        req.session_id.as_deref(),
        req.prompt_cache_key.as_deref(),
        &system_text,
        req.messages
            .iter()
            .find(|m| m.role == "user")
            .map(|m| extract_text_content(&m.content))
            .as_deref(),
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
    let effective_effort = resolved_thinking
        .clone()
        .or_else(|| state.pool.default_thinking_level());
    let (harness, user_agent) = infer_harness_from_headers(&headers);
    let turn_req = TurnRequest {
        session_key: session_key.clone(),
        model: req.model.clone(),
        thinking_level: resolved_thinking,
        full_prompt,
        delta_prompt,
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
            let (clean_text, calls) = if !tool_specs.is_empty() {
                extract_tool_calls_with_specs(
                    &resp.content,
                    &tool_specs,
                    DEFAULT_FALLBACK_TOOL_TIMEOUT_SECS,
                )
            } else {
                (resp.content, Vec::new())
            };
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
        .keep_alive(KeepAlive::default())
        .into_response();
    attach_served_headers(resp, response_id, &hdr_model, hdr_effort.as_deref())
}

#[allow(clippy::too_many_arguments)]
fn build_openai_sync_or_static_response(
    response_id: &str,
    model: &str,
    served_effort: Option<&str>,
    stream_mode: bool,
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

    if !stream_mode {
        let mut message = json!({
            "role": "assistant",
            "content": if text.is_empty() && !openai_calls.is_empty() { Value::Null } else { Value::String(text) }
        });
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
    thinking: Option<Value>,
    #[serde(default)]
    output_config: Option<Value>,
    #[serde(default)]
    thinking_level: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    task_mode: Option<bool>,
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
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
    let last_user_text = req
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(|m| extract_text_content(&m.content))
        .unwrap_or_default();

    if let Some(local_title) = maybe_generate_local_title(&system_text, &last_user_text) {
        return build_anthropic_sync_or_static_response(
            &response_id,
            &req.model,
            None,
            req.stream,
            local_title,
            Vec::new(),
            0,
            0,
        );
    }

    let tool_specs = if state.tool_bridge_enabled {
        parse_anthropic_tools(&req.tools)
    } else {
        Vec::new()
    };

    let full_prompt = build_anthropic_full_prompt(&tool_specs, &system_text, &req.messages);
    let full_input_trace = cap_text(&full_prompt, MAX_TRACE_BODY_CHARS);
    let replay_path = Some("/v1/messages".to_string());

    let delta_prompt = req.messages.last().map(|m| {
        let raw = extract_text_content(&m.content);
        if m.role == "user" && !raw.contains("[Tool Result ") {
            raw
        } else {
            format_anthropic_message(m)
        }
    });

    let (session_key, native_session) = resolve_session_identity(
        &headers,
        None,
        None,
        &system_text,
        req.messages
            .iter()
            .find(|m| m.role == "user")
            .map(|m| extract_text_content(&m.content))
            .as_deref(),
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
        full_prompt,
        delta_prompt,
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
            let (clean_text, calls) = if !tool_specs.is_empty() {
                extract_tool_calls_with_specs(
                    &resp.content,
                    &tool_specs,
                    DEFAULT_FALLBACK_TOOL_TIMEOUT_SECS,
                )
            } else {
                (resp.content, Vec::new())
            };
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
            TurnStreamItem::TextDelta(txt) => {
                if txt.is_empty() {
                    return;
                }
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
                remaining_text,
                tool_calls,
                input_tokens: _,
                output_tokens,
            } => {
                if !remaining_text.is_empty() || (tool_calls.is_empty() && !st.text_block_open) {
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

                if st.text_block_open {
                    let idx = st.next_block_idx;
                    st.pending
                        .push_back(Event::default().event("content_block_stop").data(
                            json!({ "type": "content_block_stop", "index": idx }).to_string(),
                        ));
                    st.text_block_open = false;
                    st.next_block_idx += 1;
                }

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
        .keep_alive(KeepAlive::default())
        .into_response();
    attach_served_headers(resp, response_id, &hdr_model, hdr_effort.as_deref())
}

#[allow(clippy::too_many_arguments)]
fn build_anthropic_sync_or_static_response(
    response_id: &str,
    model: &str,
    served_effort: Option<&str>,
    stream_mode: bool,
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

/// Build cold-start OpenAI prompt. When there is only a single `user` message (even with `system`
/// or `tools` headers), omit the `[USER]` role wrapper so Gemini Web never misclassifies it as
/// prompt-injection role spoofing.
fn build_openai_full_prompt(
    tool_specs: &[ToolSpec],
    system_text: &str,
    non_sys_msgs: &[&OpenAiMessage],
) -> String {
    let mut p = String::new();
    if !tool_specs.is_empty() {
        p.push_str(&build_tool_bridge_instructions(tool_specs));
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
fn build_anthropic_full_prompt(
    tool_specs: &[ToolSpec],
    system_text: &str,
    messages: &[AnthropicMessage],
) -> String {
    let mut p = String::new();
    if !tool_specs.is_empty() {
        p.push_str(&build_tool_bridge_instructions(tool_specs));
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

fn map_bridge_error_http(err: BridgeError) -> Response {
    let status = match &err {
        BridgeError::QuotaExhausted { .. } | BridgeError::Blocked { .. } => {
            StatusCode::TOO_MANY_REQUESTS
        }
        BridgeError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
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
        };
        let a1 = OpenAiMessage {
            role: "assistant".to_string(),
            content: Value::String("Hello!".to_string()),
            name: None,
            tool_call_id: None,
        };
        let u2 = OpenAiMessage {
            role: "user".to_string(),
            content: Value::String("Next question".to_string()),
            name: None,
            tool_call_id: None,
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
            }],
            stream: true,
            tools: vec![json!({"type": "function"})],
            reasoning_effort: Some("high".into()),
            thinking_level: None,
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
            thinking: None,
            output_config: Some(json!({ "effort": "high" })),
            thinking_level: None,
            reasoning_effort: None,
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
            }],
            stream: false,
            tools: Vec::new(),
            reasoning_effort: None,
            thinking_level: None,
            session_id: None,
            prompt_cache_key: None,
            task_mode: None,
            permission_mode: None,
            account_id: None,
        };
        let (_, huge_trunc) = build_openai_replay_body(&oa_huge, None, None, None, None);
        assert!(huge_trunc);
    }
}
