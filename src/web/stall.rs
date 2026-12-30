use crate::error::BridgeError;
use crate::web::cdp_client::CdpTab;
use crate::web::permissions::PermissionAuditEntry;
use serde_json::Value;
use std::time::{Duration, Instant};

pub const STOP_BTN_QUERY_JS: &str = r#"button[aria-label*="Stop"], button[aria-label*="停止"], button.stop-button, button.send-button.stop, mat-icon[fonticon="stop"], [data-mat-icon-name="stop"], button[mattooltip*="Stop"], button[mattooltip*="停止"]"#;

const EXPAND_SIDEBAR_JS: &str = r#"(() => {
    const isVis = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
    const btn = document.querySelector(
        'button[data-test-id="side-nav-menu-button"], button[aria-label*="Main menu"], button[aria-label*="主菜单"], button[aria-label*="主選單"], button[aria-label*="Expand menu"], button[aria-label*="展开菜单"]'
    );
    if (isVis(btn) && btn.getAttribute('aria-expanded') === 'false') {
        btn.click();
        return true;
    }
    return false;
})()"#;

/// Click Gemini Web's Stop (`停止`) button reliably, falling back to a trusted CDP mouse click
/// if Angular ignores synthetic `.click()`, and waiting briefly for the post-stop state to settle.
pub async fn stop_generation_reliable(tab: &CdpTab) -> bool {
    let click_script = format!(
        r#"(() => {{
            const isVis = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
            const raw = document.querySelector('{STOP_BTN_QUERY_JS}');
            const stopBtn = raw && (raw.closest('button, [role="button"]') || raw);
            if (stopBtn && isVis(stopBtn)) {{
                const rect = stopBtn.getBoundingClientRect();
                stopBtn.click();
                return {{ clicked: true, x: rect.left + rect.width / 2, y: rect.top + rect.height / 2, w: rect.width, h: rect.height }};
            }}
            return {{ clicked: false }};
        }})()"#
    );
    let probe_script = format!(
        r#"(() => {{
            const isVis = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
            const raw = document.querySelector('{STOP_BTN_QUERY_JS}');
            const stopBtn = raw && (raw.closest('button, [role="button"]') || raw);
            return Boolean(stopBtn && isVis(stopBtn));
        }})()"#
    );

    let res = tab.eval_json(&click_script).await.unwrap_or(Value::Null);
    if !res.get("clicked").and_then(|v| v.as_bool()).unwrap_or(false) {
        return false;
    }

    for step in 0..5 {
        tokio::time::sleep(Duration::from_millis(70)).await;
        let still_showing = tab
            .eval_json(&probe_script)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !still_showing {
            tokio::time::sleep(Duration::from_millis(120)).await;
            return true;
        }
        if step == 1 {
            let x = res.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let y = res.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let w = res.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let h = res.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if w > 2.0 && h > 2.0 {
                let _ = tab.click_point(x, y).await;
            }
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let still_showing = tab
        .eval_json(&probe_script)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    !still_showing
}

/// Repeatedly attempt to click Gemini Web's Stop (`停止`) button on client cancellation,
/// waiting briefly for a late-appearing Stop button right after Send, and returning `true`
/// ONLY when Stop was actually clicked and confirmed disappeared within `max_wait`.
pub async fn stop_generation_for_cancel(tab: &CdpTab, max_wait: Duration) -> bool {
    let deadline = Instant::now() + max_wait;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        if let Ok(true) = tokio::time::timeout(remaining, stop_generation_reliable(tab)).await {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left <= Duration::from_millis(40) {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(80).min(left)).await;
    }
}

/// Try clicking Gemini Web's in-page Regenerate / Redo (`重新生成` / `重试` / `↻`) button
/// on the latest model turn after a pre-output stall. Returns `Some(base_reply_count)` if resumed.
pub async fn try_click_regenerate_button(tab: &CdpTab) -> Option<usize> {
    let script = r#"(() => {
        const isVis = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
        const inSidebar = (el) => Boolean(el && el.closest('conversations-list, side-navigation, mat-sidenav, nav, [role="navigation"]'));
        const responses = Array.from(document.querySelectorAll('model-response, [data-message-author-role="model"]'));
        const count = responses.length;
        const scope = count > 0 ? responses[count - 1] : (document.querySelector('chat-window, main') || document.body);
        const keywords = ['重新生成', '重试', '重新回答', 'regenerate', 'redo', 'retry', 'try again'];
        const btns = Array.from(scope.querySelectorAll('button, [role="button"]'));
        for (let i = btns.length - 1; i >= 0; i--) {
            const btn = btns[i];
            if (!isVis(btn) || inSidebar(btn) || btn.disabled || btn.getAttribute('aria-disabled') === 'true') continue;
            const aria = ((btn.getAttribute('aria-label') || '') + ' ' + (btn.getAttribute('mattooltip') || '') + ' ' + (btn.getAttribute('title') || '')).trim().toLowerCase();
            const hasIcon = Boolean(btn.querySelector('mat-icon[fonticon="refresh"], mat-icon[data-mat-icon-name="refresh"], mat-icon[fonticon="replay"], mat-icon[data-mat-icon-name="replay"]'));
            const txt = (btn.innerText || '').trim().toLowerCase();
            if (hasIcon || (aria && keywords.some(k => aria.includes(k))) || (txt && keywords.some(k => txt === k))) {
                const rect = btn.getBoundingClientRect();
                btn.click();
                return { clicked: true, count, x: rect.left + rect.width / 2, y: rect.top + rect.height / 2, w: rect.width, h: rect.height };
            }
        }
        return { clicked: false, count };
    })()"#;

    let res = tab.eval_json(script).await.unwrap_or(Value::Null);
    if !res.get("clicked").and_then(|v| v.as_bool()).unwrap_or(false) {
        return None;
    }
    let count_before = res.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let check_gen_script = format!(
        r#"(() => {{
            const isVis = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
            const raw = document.querySelector('{STOP_BTN_QUERY_JS}');
            const stopBtn = raw && (raw.closest('button, [role="button"]') || raw);
            const spin = document.querySelector('model-response mat-progress-spinner, model-response [aria-busy="true"], .thinking-indicator');
            const responses = document.querySelectorAll('model-response, [data-message-author-role="model"]').length;
            return {{ active: Boolean((stopBtn && isVis(stopBtn)) || (spin && isVis(spin))), responses }};
        }})()"#
    );

    for step in 0..6 {
        tokio::time::sleep(Duration::from_millis(180)).await;
        if let Ok(st) = tab.eval_json(&check_gen_script).await {
            let active = st.get("active").and_then(|v| v.as_bool()).unwrap_or(false);
            let cur_resp = st.get("responses").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            if active || cur_resp > count_before {
                let base = if cur_resp > count_before {
                    count_before
                } else {
                    cur_resp.saturating_sub(1)
                };
                return Some(base);
            }
        }
        if step == 1 {
            let x = res.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let y = res.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let w = res.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let h = res.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if w > 2.0 && h > 2.0 {
                let _ = tab.click_point(x, y).await;
            }
        }
    }
    None
}

async fn is_blank_composer_ready(tab: &CdpTab) -> bool {
    let script = r#"(() => {
        const turns = document.querySelectorAll('user-query, model-response, [data-message-author-role], user-query-content');
        if (turns.length > 0) return false;
        const ed = document.querySelector('div.ql-editor[contenteditable="true"], rich-textarea [contenteditable="true"], [role="textbox"][contenteditable="true"], textarea');
        return Boolean(ed && (ed.offsetParent !== null || ed.getClientRects().length > 0));
    })()"#;
    tab.eval_json(script)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Clear a stopped pre-output stalled turn in-place inside the same browser tab via the
///「新对话 / New chat」SPA button (without creating any extra tabs), so re-sending the prompt
/// never gets polluted by `"你已让系统停止这条回答"` or `"继续"`.
/// Returns `Ok(true)` if cleared via SPA button, or `Ok(false)` if it fell back to `tab.navigate(app_url)`.
pub async fn clear_stalled_turn_via_new_chat(
    tab: &CdpTab,
    app_url: &str,
    deadline: Instant,
) -> Result<bool, BridgeError> {
    if is_blank_composer_ready(tab).await {
        return Ok(true);
    }

    let click_new_js = r#"(() => {
        const isVisible = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
        const clickTarget = (el) => {
            const rect = el.getBoundingClientRect();
            el.click();
            return { clicked: true, x: rect.left + rect.width / 2, y: rect.top + rect.height / 2, w: rect.width, h: rect.height };
        };
        const directSelectors = [
            '[data-test-id="new-chat-button"] button',
            '[data-test-id="new-chat-button"] a',
            '[data-test-id="new-chat-button"]',
            'button.new-chat-button',
            'a.new-chat-button'
        ];
        for (const s of directSelectors) {
            const el = document.querySelector(s);
            if (isVisible(el) && !el.disabled && el.getAttribute('aria-disabled') !== 'true') {
                return clickTarget(el);
            }
        }
        const keywords = ['new chat', 'start new chat', '发起新对话', '新对话', '新建对话', '新增對話', '開啟新對話'];
        const candidates = Array.from(document.querySelectorAll('button, a, [role="button"]'));
        for (const el of candidates) {
            if (!isVisible(el) || el.disabled || el.getAttribute('aria-disabled') === 'true') continue;
            const aria = (el.getAttribute('aria-label') || el.getAttribute('mattooltip') || el.getAttribute('title') || '').trim().toLowerCase();
            if (aria && keywords.some(k => aria.includes(k))) return clickTarget(el);
            const icon = el.querySelector('mat-icon[fonticon="edit_square"], mat-icon[data-mat-icon-name="edit_square"]');
            if (icon) return clickTarget(el);
            const txt = (el.innerText || '').trim().toLowerCase();
            if (txt && keywords.some(k => txt === k)) return clickTarget(el);
        }
        return { clicked: false };
    })()"#;

    let mut res = tab.eval_json(click_new_js).await.unwrap_or(Value::Null);
    if !res.get("clicked").and_then(|v| v.as_bool()).unwrap_or(false) {
        if tab
            .eval_json(EXPAND_SIDEBAR_JS)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
            res = tab.eval_json(click_new_js).await.unwrap_or(Value::Null);
        }
    }

    if res.get("clicked").and_then(|v| v.as_bool()).unwrap_or(false) {
        let wait_until = (Instant::now() + Duration::from_secs(4)).min(deadline);
        let mut tried_cdp = false;
        while Instant::now() < wait_until {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if is_blank_composer_ready(tab).await {
                tokio::time::sleep(Duration::from_millis(160)).await;
                return Ok(true);
            }
            if !tried_cdp {
                tried_cdp = true;
                let x = res.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let y = res.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let w = res.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let h = res.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
                if w > 2.0 && h > 2.0 {
                    let _ = tab.click_point(x, y).await;
                }
            }
        }
    }

    tab.navigate(app_url).await?;
    tokio::time::sleep(Duration::from_millis(450)).await;
    Ok(false)
}

/// Try clicking Gemini Web's post-stop「继续 / Continue」pill button (used strictly for mid-stream
/// stalls where partial tokens were already emitted).
pub async fn try_click_continue_button(tab: &CdpTab) -> bool {
    let script = r#"(() => {
        const isVis = (el) => Boolean(el && (el.offsetParent !== null || el.getClientRects().length > 0));
        const inExcluded = (el) => Boolean(el && el.closest(
            'conversations-list, side-navigation, mat-sidenav, nav, [role="navigation"], input-container, .input-area-container, .gem-banner-container'
        ));
        const root = document.querySelector('chat-window, main') || document.body;
        const exactWords = ['继续', '繼續', 'continue', '继续生成', 'continue generating'];
        const btns = Array.from(root.querySelectorAll('button, [role="button"]'));
        for (let i = btns.length - 1; i >= 0; i--) {
            const btn = btns[i];
            if (!isVis(btn) || inExcluded(btn) || btn.disabled || btn.getAttribute('aria-disabled') === 'true') continue;
            const clean = btn.cloneNode(true);
            clean.querySelectorAll('mat-icon, .mat-icon, svg').forEach(n => n.remove());
            const txt = (clean.innerText || '').replace(/\s+/g, ' ').trim().toLowerCase();
            const aria = (btn.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim().toLowerCase();
            if (exactWords.includes(txt) || exactWords.includes(aria)) {
                const rect = btn.getBoundingClientRect();
                btn.click();
                return { clicked: true, x: rect.left + rect.width / 2, y: rect.top + rect.height / 2, w: rect.width, h: rect.height };
            }
        }
        return { clicked: false };
    })()"#;

    let res = tab.eval_json(script).await.unwrap_or(Value::Null);
    if !res.get("clicked").and_then(|v| v.as_bool()).unwrap_or(false) {
        return false;
    }
    tokio::time::sleep(Duration::from_millis(180)).await;
    let check_gen = format!(
        r#"(() => {{
            const raw = document.querySelector('{STOP_BTN_QUERY_JS}');
            const stopBtn = raw && (raw.closest('button, [role="button"]') || raw);
            return Boolean(stopBtn && (stopBtn.offsetParent !== null || stopBtn.getClientRects().length > 0));
        }})()"#
    );
    let started = tab
        .eval_json(&check_gen)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !started {
        let x = res.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let y = res.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let w = res.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let h = res.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if w > 2.0 && h > 2.0 {
            let _ = tab.click_point(x, y).await;
            tokio::time::sleep(Duration::from_millis(140)).await;
        }
    }
    true
}

pub fn effective_stall_timeout_secs(
    configured_secs: u64,
    model: &str,
    thinking_level: Option<&str>,
) -> u64 {
    if configured_secs == 0 {
        return 0;
    }
    let low_model = model.to_ascii_lowercase();
    let is_deep = thinking_level.is_some_and(|t| t.eq_ignore_ascii_case("high"))
        || low_model.contains("carbon")
        || low_model.contains("ultra");
    if is_deep && configured_secs >= 15 {
        configured_secs.max(25)
    } else {
        configured_secs
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomProgressSnapshot {
    pub count: usize,
    pub text_utf16_len: usize,
    pub thought_len: usize,
    pub status_sig: String,
    pub paused_for_input: bool,
}

#[derive(Debug)]
pub struct DomProgressTracker {
    last_snapshot: Option<DomProgressSnapshot>,
    last_progress_at: Instant,
    pre_output_timeout: Option<Duration>,
    mid_stream_timeout: Option<Duration>,
}

impl DomProgressTracker {
    pub fn new(stall_timeout_secs: u64, now: Instant) -> Self {
        let (pre, mid) = if stall_timeout_secs == 0 {
            (None, None)
        } else {
            (
                Some(Duration::from_secs(stall_timeout_secs)),
                Some(Duration::from_secs(stall_timeout_secs.saturating_add(5))),
            )
        };
        Self {
            last_snapshot: None,
            last_progress_at: now,
            pre_output_timeout: pre,
            mid_stream_timeout: mid,
        }
    }

    pub fn reset(&mut self, now: Instant) {
        self.last_progress_at = now;
    }

    /// Observe a DOM snapshot and return `Some(stalled_duration)` only when zero DOM progress
    /// (no reply count change, no thought character growth, no tool status header change, no text
    /// growth, and not paused on a permission/input prompt) has occurred for the stall window.
    pub fn observe(
        &mut self,
        snap: DomProgressSnapshot,
        now: Instant,
        has_output: bool,
    ) -> Option<Duration> {
        let limit = if has_output {
            self.mid_stream_timeout?
        } else {
            self.pre_output_timeout?
        };

        if snap.paused_for_input {
            self.last_progress_at = now;
            self.last_snapshot = Some(snap);
            return None;
        }

        let progressed = match &self.last_snapshot {
            None => true,
            Some(prev) => {
                prev.paused_for_input
                    || prev.count != snap.count
                    || prev.text_utf16_len != snap.text_utf16_len
                    || prev.thought_len != snap.thought_len
                    || prev.status_sig != snap.status_sig
            }
        };

        if progressed {
            self.last_progress_at = now;
            self.last_snapshot = Some(snap);
            return None;
        }

        let elapsed = now.saturating_duration_since(self.last_progress_at);
        (elapsed >= limit).then_some(elapsed)
    }
}

pub enum WaitStreamOutcome {
    Completed {
        content: String,
        thoughts: Option<String>,
        ttft_ms: Option<u64>,
        audits: Vec<PermissionAuditEntry>,
        resumed_in_place: bool,
    },
    GenericError {
        text: String,
        audits: Vec<PermissionAuditEntry>,
    },
    StalledPreOutput {
        elapsed_secs: u64,
        audits: Vec<PermissionAuditEntry>,
    },
    StalledMidStream {
        partial_text: String,
        partial_thoughts: Option<String>,
        ttft_ms: Option<u64>,
        elapsed_secs: u64,
        audits: Vec<PermissionAuditEntry>,
    },
}

pub const DEFAULT_MAX_GUARDED_FALLBACKS: usize = 2;

/// Concrete input mechanism used to trigger prompt submission on Gemini Web.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendDispatchMethod {
    DomClick,
    CdpClick,
    EnterKey,
}

/// Positive DOM evidence proving a dispatched submission took effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendConfirmEvidence {
    /// Composer text (and any pending attachment chips) cleared after dispatch.
    ComposerCleared,
    /// A new user query turn appeared in the conversation DOM after dispatch.
    UserMessageAppeared,
    /// Active generation indicators appeared (Stop button, spinner/busy header, or new model response).
    GenerationStarted,
}

/// Explicit lifecycle state of a single prompt submission attempt.
/// Strictly distinguishes pre-send failures (`PreSendFailed`, safe to retry/relay) from
/// post-dispatch ambiguity (`MaybeSent`), where blind re-sending and automatic account relay
/// are forbidden until triple DOM verification resolves whether Gemini already accepted the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendState {
    /// Preparing attachments / composer focus / text injection before any send trigger fires.
    Preparing,
    /// Composer verified non-empty and idle; permitted to fire the next guarded send trigger.
    ReadyToSend,
    /// A send trigger was dispatched and is awaiting confirmation within the poll window.
    Dispatched { via: SendDispatchMethod },
    /// A send trigger fired, but subsequent confirmation failed/timed out or DOM verification
    /// remained inconclusive. Blind resend and automatic account relay are strictly forbidden.
    MaybeSent {
        via: SendDispatchMethod,
        reason: String,
    },
    /// Submission confirmed via composer clear, new user message, or generation indicators.
    ConfirmedSent { evidence: SendConfirmEvidence },
    /// Failed strictly before any send trigger was ever dispatched. Safe for pre-send recovery/relay.
    PreSendFailed { reason: String },
}

impl SendState {
    pub fn allows_guarded_dispatch(&self) -> bool {
        matches!(self, Self::ReadyToSend)
    }

    pub fn is_maybe_sent(&self) -> bool {
        matches!(self, Self::MaybeSent { .. })
    }

    pub fn is_pre_send_failed(&self) -> bool {
        matches!(self, Self::PreSendFailed { .. })
    }

    pub fn is_confirmed_sent(&self) -> bool {
        matches!(self, Self::ConfirmedSent { .. })
    }

    /// True once any send trigger has been fired (or confirmed), so tab cleanup must treat the
    /// turn as potentially submitted rather than a clean untouched composer.
    pub fn may_have_reached_server(&self) -> bool {
        matches!(
            self,
            Self::Dispatched { .. } | Self::MaybeSent { .. } | Self::ConfirmedSent { .. }
        )
    }

    /// Guard automatic account relay (`run_in_slot`) against duplicating an already/possibly sent
    /// turn:
    /// - Never relay once any output delta was emitted.
    /// - Never relay in `Dispatched` or `MaybeSent` (ambiguous post-dispatch state).
    /// - Allow `QuotaExhausted` / `LoginRequired` relay when still pre-send (`Preparing`,
    ///   `ReadyToSend`, `PreSendFailed`).
    /// - After `ConfirmedSent`, allow relay ONLY for explicit server-side `QuotaExhausted`
    ///   before any tokens were emitted (preserving multi-account quota relay without duplicating
    ///   ambiguous failures).
    pub fn allows_account_relay(&self, err: &BridgeError, emitted_any: bool) -> bool {
        if emitted_any {
            return false;
        }
        match self {
            Self::Preparing | Self::ReadyToSend | Self::PreSendFailed { .. } => {
                matches!(
                    err,
                    BridgeError::QuotaExhausted { .. } | BridgeError::LoginRequired(_)
                )
            }
            Self::Dispatched { .. } | Self::MaybeSent { .. } => false,
            Self::ConfirmedSent { .. } => matches!(err, BridgeError::QuotaExhausted { .. }),
        }
    }
}

/// Normalize DOM text snippets for deterministic comparison across whitespace/casing differences.
pub fn normalize_dom_probe_text(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut last_space = true;
    let mut count = 0usize;
    for ch in text.trim().chars() {
        if count >= max_chars {
            break;
        }
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
                count += 1;
            }
        } else {
            for lc in ch.to_lowercase() {
                if count >= max_chars {
                    break;
                }
                out.push(lc);
                count += 1;
            }
            last_space = false;
        }
    }
    out.trim().to_string()
}

/// Baseline DOM counts/snippets captured immediately before firing any send trigger.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SendDomBaseline {
    pub user_query_count: usize,
    pub model_response_count: usize,
    pub had_attachments: bool,
    pub last_user_query_text: String,
    pub prompt_snippet: String,
}

/// Fresh DOM probe snapshot used for confirmation polling and `MaybeSent` triple DOM verification:
/// 1. User message presence (`user_query_count` / `latest_user_query_text`)
/// 2. Generation state (`stop_visible` / `thinking_or_busy` / `model_response_count`)
/// 3. Composer & attachment clear state (`editor_present` / `editor_empty` / `pending_attachment_chips`)
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SendDomVerificationSnapshot {
    pub editor_present: bool,
    pub editor_empty: bool,
    pub has_text: bool,
    pub pending_attachment_chips: usize,
    pub stop_visible: bool,
    pub thinking_or_busy: bool,
    pub user_query_count: usize,
    pub model_response_count: usize,
    pub latest_user_query_text: String,
    pub send_button_available: bool,
}

/// Verdict produced by triple DOM verification when resolving `SendState::MaybeSent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaybeSentVerdict {
    /// Positive DOM evidence confirmed the prompt was already submitted; proceed to reply wait.
    ConfirmedSent(SendConfirmEvidence),
    /// All three checks are negative and the composer still clearly holds unsent text;
    /// at most one guarded fallback trigger is permitted if budget remains.
    ConfirmedNotSent,
    /// Probe unavailable or DOM state inconclusive; forbid resend and forbid account relay.
    StillAmbiguous { reason: String },
}

/// Evaluate the three DOM verification dimensions against the pre-send baseline:
/// 1. New user query message appeared (count increase or changed text matching prompt snippet)
/// 2. Generation state active (Stop button visible, spinner/busy indicator, or model response count grew)
/// 3. Composer text & pending attachment chips cleared while editor remains mounted
pub fn evaluate_triple_dom_verification(
    baseline: &SendDomBaseline,
    snap: Option<&SendDomVerificationSnapshot>,
) -> MaybeSentVerdict {
    let Some(s) = snap else {
        return MaybeSentVerdict::StillAmbiguous {
            reason: "DOM verification probe unavailable".to_string(),
        };
    };

    // Dimension 1: New user message appeared in conversation DOM.
    if s.user_query_count > baseline.user_query_count {
        return MaybeSentVerdict::ConfirmedSent(SendConfirmEvidence::UserMessageAppeared);
    }
    if s.user_query_count > 0 {
        let cur_u = normalize_dom_probe_text(&s.latest_user_query_text, 80);
        let base_u = normalize_dom_probe_text(&baseline.last_user_query_text, 80);
        let prompt_snip = normalize_dom_probe_text(&baseline.prompt_snippet, 48);
        if !cur_u.is_empty()
            && cur_u != base_u
            && !prompt_snip.is_empty()
            && (cur_u.contains(&prompt_snip)
                || ((cur_u.chars().count() >= 6 || cur_u == prompt_snip)
                    && prompt_snip.contains(&cur_u)))
        {
            return MaybeSentVerdict::ConfirmedSent(SendConfirmEvidence::UserMessageAppeared);
        }
    }

    // Dimension 2: Active generation or new model response appeared.
    if s.stop_visible
        || s.thinking_or_busy
        || s.model_response_count > baseline.model_response_count
    {
        return MaybeSentVerdict::ConfirmedSent(SendConfirmEvidence::GenerationStarted);
    }

    // Dimension 3: Composer text and any pending attachment chips cleared.
    if s.editor_present
        && s.editor_empty
        && (!baseline.had_attachments || s.pending_attachment_chips == 0)
    {
        return MaybeSentVerdict::ConfirmedSent(SendConfirmEvidence::ComposerCleared);
    }

    // Negative proof: only declare `ConfirmedNotSent` when composer is mounted and still holds
    // unsent text with zero signs of user message or generation.
    if s.editor_present && s.has_text {
        return MaybeSentVerdict::ConfirmedNotSent;
    }

    if !s.editor_present {
        return MaybeSentVerdict::StillAmbiguous {
            reason: "Composer editor not mounted during triple DOM verification".to_string(),
        };
    }
    if s.editor_empty && baseline.had_attachments && s.pending_attachment_chips > 0 {
        return MaybeSentVerdict::StillAmbiguous {
            reason: "Composer text cleared while attachment chips still remain".to_string(),
        };
    }
    MaybeSentVerdict::StillAmbiguous {
        reason: "Composer state neither confirmed sent nor clearly holding unsent text".to_string(),
    }
}

/// Explicit state machine enforcing anti-blind-resend and `MaybeSent` triple DOM verification.
#[derive(Debug, Clone)]
pub struct SendStateMachine {
    state: SendState,
    baseline: SendDomBaseline,
    dispatch_attempts: usize,
    last_dispatch_method: Option<SendDispatchMethod>,
    triple_dom_checks: usize,
    max_guarded_fallbacks: usize,
}

impl SendStateMachine {
    pub fn new(baseline: SendDomBaseline) -> Self {
        Self::with_max_fallbacks(baseline, DEFAULT_MAX_GUARDED_FALLBACKS)
    }

    pub fn with_max_fallbacks(baseline: SendDomBaseline, max_guarded_fallbacks: usize) -> Self {
        Self {
            state: SendState::Preparing,
            baseline,
            dispatch_attempts: 0,
            last_dispatch_method: None,
            triple_dom_checks: 0,
            max_guarded_fallbacks,
        }
    }

    pub fn state(&self) -> &SendState {
        &self.state
    }

    pub fn into_state(self) -> SendState {
        self.state
    }

    pub fn baseline(&self) -> &SendDomBaseline {
        &self.baseline
    }

    pub fn set_baseline(&mut self, baseline: SendDomBaseline) {
        if self.dispatch_attempts == 0 {
            self.baseline = baseline;
        }
    }

    pub fn dispatch_attempts(&self) -> usize {
        self.dispatch_attempts
    }

    pub fn triple_dom_checks(&self) -> usize {
        self.triple_dom_checks
    }

    pub fn has_dispatched(&self) -> bool {
        self.dispatch_attempts > 0
    }

    pub fn mark_ready(&mut self) -> Result<(), String> {
        match self.state {
            SendState::Preparing => {
                self.state = SendState::ReadyToSend;
                Ok(())
            }
            SendState::ReadyToSend => Ok(()),
            _ => Err(format!(
                "cannot mark ReadyToSend from state {:?}",
                self.state
            )),
        }
    }

    /// Record a failure before any send trigger was dispatched. If a send trigger has already
    /// fired, this structurally refuses to downgrade to `PreSendFailed` and preserves `MaybeSent`
    /// (or `ConfirmedSent`).
    pub fn mark_pre_send_failed(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        if self.dispatch_attempts == 0
            && matches!(self.state, SendState::Preparing | SendState::ReadyToSend)
        {
            self.state = SendState::PreSendFailed { reason };
        } else if !self.state.is_confirmed_sent() {
            let via = self
                .last_dispatch_method
                .unwrap_or(SendDispatchMethod::DomClick);
            self.state = SendState::MaybeSent { via, reason };
        }
    }

    /// Transition `ReadyToSend -> Dispatched`. Refuses any attempt to dispatch from `MaybeSent`,
    /// `Dispatched`, `ConfirmedSent`, `Preparing`, or `PreSendFailed` (forbidding blind resend).
    pub fn begin_dispatch(&mut self, via: SendDispatchMethod) -> Result<(), String> {
        if !self.state.allows_guarded_dispatch() {
            return Err(format!(
                "blind resend forbidden while SendState is {:?}",
                self.state
            ));
        }
        self.dispatch_attempts += 1;
        self.last_dispatch_method = Some(via);
        self.state = SendState::Dispatched { via };
        Ok(())
    }

    /// Observe a DOM snapshot during the immediate post-dispatch confirmation window.
    pub fn observe_confirmation_probe(
        &mut self,
        snap: &SendDomVerificationSnapshot,
    ) -> Option<SendConfirmEvidence> {
        if !matches!(self.state, SendState::Dispatched { .. }) {
            return None;
        }
        if let MaybeSentVerdict::ConfirmedSent(evidence) =
            evaluate_triple_dom_verification(&self.baseline, Some(snap))
        {
            self.state = SendState::ConfirmedSent { evidence };
            return Some(evidence);
        }
        None
    }

    /// Transition `Dispatched -> MaybeSent` when immediate confirmation fails or times out.
    pub fn mark_confirmation_failed(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        match self.state {
            SendState::Dispatched { via } | SendState::MaybeSent { via, .. } => {
                self.state = SendState::MaybeSent { via, reason };
            }
            _ => {}
        }
    }

    /// Run mandatory triple DOM verification to resolve `MaybeSent` (or an unexpected pre-click
    /// clear). Only unlocks `ReadyToSend` when conclusively proven `ConfirmedNotSent` AND guarded
    /// fallback budget remains; otherwise stays in `ConfirmedSent` or `MaybeSent`.
    pub fn apply_triple_dom_verification(
        &mut self,
        snap: Option<&SendDomVerificationSnapshot>,
    ) -> MaybeSentVerdict {
        self.triple_dom_checks += 1;
        let verdict = evaluate_triple_dom_verification(&self.baseline, snap);
        match &verdict {
            MaybeSentVerdict::ConfirmedSent(evidence) => {
                self.state = SendState::ConfirmedSent {
                    evidence: *evidence,
                };
            }
            MaybeSentVerdict::ConfirmedNotSent => {
                if matches!(
                    self.state,
                    SendState::MaybeSent { .. } | SendState::Dispatched { .. }
                ) {
                    if self.dispatch_attempts <= self.max_guarded_fallbacks {
                        self.state = SendState::ReadyToSend;
                    } else {
                        let via = self
                            .last_dispatch_method
                            .unwrap_or(SendDispatchMethod::DomClick);
                        self.state = SendState::MaybeSent {
                            via,
                            reason: "Guarded send fallback budget exhausted without confirmation"
                                .to_string(),
                        };
                    }
                }
            }
            MaybeSentVerdict::StillAmbiguous { reason } => {
                if self.dispatch_attempts > 0 && !self.state.is_confirmed_sent() {
                    let via = self
                        .last_dispatch_method
                        .unwrap_or(SendDispatchMethod::DomClick);
                    self.state = SendState::MaybeSent {
                        via,
                        reason: reason.clone(),
                    };
                }
            }
        }
        verdict
    }
}

/// Pure debounce gate for `ensure_temporary_chat`: never fire a second same-coordinate CDP click
/// if already attempted, if temporary chat is already active, or before `debounce_ms` has elapsed.
pub fn should_fire_temp_chat_cdp_fallback(
    already_tried: bool,
    active_now: bool,
    elapsed_ms: u64,
    debounce_ms: u64,
) -> bool {
    !already_tried && !active_now && elapsed_ms >= debounce_ms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_tracker_detects_empty_spinner_hang_at_threshold() {
        let t0 = Instant::now();
        let mut tracker = DomProgressTracker::new(15, t0);
        let snap = DomProgressSnapshot {
            count: 1,
            text_utf16_len: 0,
            thought_len: 0,
            status_sig: String::new(),
            paused_for_input: false,
        };
        assert_eq!(tracker.observe(snap.clone(), t0, false), None);
        assert_eq!(
            tracker.observe(snap.clone(), t0 + Duration::from_secs(14), false),
            None
        );
        assert_eq!(
            tracker.observe(snap, t0 + Duration::from_secs(15), false),
            Some(Duration::from_secs(15))
        );
    }

    #[test]
    fn stall_tracker_never_interrupts_active_thinking_or_permission_wait() {
        let t0 = Instant::now();
        let mut tracker = DomProgressTracker::new(15, t0);

        for step in 0..8 {
            let now = t0 + Duration::from_secs(step * 6);
            let snap = DomProgressSnapshot {
                count: 1,
                text_utf16_len: 0,
                thought_len: (step as usize) * 85,
                status_sig: "正在思考".to_string(),
                paused_for_input: false,
            };
            assert_eq!(tracker.observe(snap, now, false), None);
        }

        let t_card = t0 + Duration::from_secs(50);
        let card_snap = DomProgressSnapshot {
            count: 1,
            text_utf16_len: 0,
            thought_len: 595,
            status_sig: "正在等待你输入".to_string(),
            paused_for_input: true,
        };
        assert_eq!(tracker.observe(card_snap.clone(), t_card, false), None);
        assert_eq!(
            tracker.observe(card_snap, t_card + Duration::from_secs(35), false),
            None
        );
    }

    #[test]
    fn stall_tracker_uses_longer_window_mid_stream_and_respects_disable() {
        let t0 = Instant::now();
        let mut tracker = DomProgressTracker::new(15, t0);
        let snap = DomProgressSnapshot {
            count: 1,
            text_utf16_len: 128,
            thought_len: 40,
            status_sig: String::new(),
            paused_for_input: false,
        };
        assert_eq!(tracker.observe(snap.clone(), t0, true), None);
        assert_eq!(
            tracker.observe(snap.clone(), t0 + Duration::from_secs(16), true),
            None
        );
        assert_eq!(
            tracker.observe(snap.clone(), t0 + Duration::from_secs(20), true),
            Some(Duration::from_secs(20))
        );

        let mut disabled = DomProgressTracker::new(0, t0);
        assert_eq!(disabled.observe(snap.clone(), t0, false), None);
        assert_eq!(
            disabled.observe(snap, t0 + Duration::from_secs(300), false),
            None
        );
    }

    #[test]
    fn effective_stall_timeout_scales_for_high_thinking_and_carbon() {
        assert_eq!(
            effective_stall_timeout_secs(0, "gemini-4-carbon", Some("high")),
            0
        );
        assert_eq!(effective_stall_timeout_secs(15, "gemini-web-auto", None), 15);
        assert_eq!(
            effective_stall_timeout_secs(15, "gemini-4-neon", Some("medium")),
            15
        );
        assert_eq!(
            effective_stall_timeout_secs(15, "gemini-4-neon", Some("high")),
            25
        );
        assert_eq!(effective_stall_timeout_secs(15, "gemini-4-carbon", None), 25);
        assert_eq!(
            effective_stall_timeout_secs(8, "gemini-4-carbon", Some("high")),
            8
        );
    }

    #[test]
    fn send_state_machine_distinguishes_pre_send_failed_from_maybe_sent_and_blocks_downgrade() {
        let mut pre_sm = SendStateMachine::new(SendDomBaseline::default());
        assert_eq!(pre_sm.state(), &SendState::Preparing);
        assert!(!pre_sm.state().may_have_reached_server());
        pre_sm.mark_pre_send_failed("attachment upload failed");
        assert!(pre_sm.state().is_pre_send_failed());
        assert!(!pre_sm.state().is_maybe_sent());
        assert!(!pre_sm.state().may_have_reached_server());
        assert_eq!(pre_sm.dispatch_attempts(), 0);
        assert!(pre_sm.begin_dispatch(SendDispatchMethod::DomClick).is_err());

        let mut post_sm = SendStateMachine::new(SendDomBaseline::default());
        post_sm.mark_ready().expect("Preparing -> ReadyToSend");
        post_sm
            .begin_dispatch(SendDispatchMethod::DomClick)
            .expect("ReadyToSend -> Dispatched");
        assert!(post_sm.state().may_have_reached_server());
        assert_eq!(post_sm.dispatch_attempts(), 1);

        // Once a send trigger has fired, `mark_pre_send_failed` must NEVER downgrade to PreSendFailed.
        post_sm.mark_pre_send_failed("late error after click");
        assert!(post_sm.state().is_maybe_sent());
        assert!(!post_sm.state().is_pre_send_failed());
        assert!(post_sm.state().may_have_reached_server());
    }

    #[test]
    fn send_state_machine_forbids_blind_resend_until_triple_dom_verification_proves_not_sent() {
        let baseline = SendDomBaseline {
            user_query_count: 1,
            model_response_count: 1,
            had_attachments: false,
            last_user_query_text: "previous turn".into(),
            prompt_snippet: "new prompt payload".into(),
        };
        let mut sm = SendStateMachine::new(baseline);
        sm.mark_ready().unwrap();
        sm.begin_dispatch(SendDispatchMethod::DomClick).unwrap();

        // Blind resend while Dispatched is forbidden.
        assert!(sm.begin_dispatch(SendDispatchMethod::CdpClick).is_err());

        sm.mark_confirmation_failed("confirmation timeout");
        assert!(sm.state().is_maybe_sent());
        // Blind resend while MaybeSent is forbidden.
        assert!(sm.begin_dispatch(SendDispatchMethod::CdpClick).is_err());

        // Unavailable DOM probe keeps MaybeSent and forbids resend.
        assert!(matches!(
            sm.apply_triple_dom_verification(None),
            MaybeSentVerdict::StillAmbiguous { .. }
        ));
        assert!(sm.state().is_maybe_sent());
        assert_eq!(sm.triple_dom_checks(), 1);
        assert!(sm.begin_dispatch(SendDispatchMethod::CdpClick).is_err());

        // Unmounted editor keeps MaybeSent and forbids resend.
        let unmounted = SendDomVerificationSnapshot {
            editor_present: false,
            user_query_count: 1,
            model_response_count: 1,
            ..Default::default()
        };
        assert!(matches!(
            sm.apply_triple_dom_verification(Some(&unmounted)),
            MaybeSentVerdict::StillAmbiguous { .. }
        ));
        assert!(sm.state().is_maybe_sent());
        assert!(sm.begin_dispatch(SendDispatchMethod::CdpClick).is_err());

        // Conclusive ConfirmedNotSent unlocks a single guarded fallback.
        let not_sent = SendDomVerificationSnapshot {
            editor_present: true,
            editor_empty: false,
            has_text: true,
            stop_visible: false,
            thinking_or_busy: false,
            user_query_count: 1,
            model_response_count: 1,
            latest_user_query_text: "previous turn".into(),
            send_button_available: true,
            ..Default::default()
        };
        assert_eq!(
            sm.apply_triple_dom_verification(Some(&not_sent)),
            MaybeSentVerdict::ConfirmedNotSent
        );
        assert_eq!(sm.state(), &SendState::ReadyToSend);

        // Guarded fallback 1 (CDP click) -> MaybeSent -> ConfirmedNotSent -> Guarded fallback 2 (Enter)
        sm.begin_dispatch(SendDispatchMethod::CdpClick).unwrap();
        sm.mark_confirmation_failed("cdp click timeout");
        assert_eq!(
            sm.apply_triple_dom_verification(Some(&not_sent)),
            MaybeSentVerdict::ConfirmedNotSent
        );
        sm.begin_dispatch(SendDispatchMethod::EnterKey).unwrap();
        assert_eq!(sm.dispatch_attempts(), 3);
        sm.mark_confirmation_failed("enter timeout");

        // Guarded fallback budget (default 2 fallbacks => 3 total dispatches) exhausted:
        // even ConfirmedNotSent must lock MaybeSent and refuse any further dispatch.
        assert_eq!(
            sm.apply_triple_dom_verification(Some(&not_sent)),
            MaybeSentVerdict::ConfirmedNotSent
        );
        assert!(sm.state().is_maybe_sent());
        assert!(sm.begin_dispatch(SendDispatchMethod::DomClick).is_err());
    }

    #[test]
    fn triple_dom_verification_resolves_all_three_dimensions_and_avoids_false_positives() {
        let baseline = SendDomBaseline {
            user_query_count: 2,
            model_response_count: 2,
            had_attachments: false,
            last_user_query_text: "hello world previous".into(),
            prompt_snippet: "explain rust borrow checker rules".into(),
        };

        // Dimension 1a: user_query_count grew -> ConfirmedSent(UserMessageAppeared) even if composer not yet cleared.
        let dim1_count = SendDomVerificationSnapshot {
            editor_present: true,
            has_text: true,
            user_query_count: 3,
            model_response_count: 2,
            ..Default::default()
        };
        assert_eq!(
            evaluate_triple_dom_verification(&baseline, Some(&dim1_count)),
            MaybeSentVerdict::ConfirmedSent(SendConfirmEvidence::UserMessageAppeared)
        );

        // Dimension 1b: virtualized user query replaced with matching prompt snippet -> UserMessageAppeared.
        let dim1_text = SendDomVerificationSnapshot {
            editor_present: true,
            has_text: true,
            user_query_count: 2,
            model_response_count: 2,
            latest_user_query_text: "Explain   Rust Borrow Checker Rules in detail".into(),
            ..Default::default()
        };
        assert_eq!(
            evaluate_triple_dom_verification(&baseline, Some(&dim1_text)),
            MaybeSentVerdict::ConfirmedSent(SendConfirmEvidence::UserMessageAppeared)
        );

        // Repeated identical prompt in multi-turn chat MUST NOT trigger false UserMessageAppeared.
        let repeat_baseline = SendDomBaseline {
            user_query_count: 2,
            model_response_count: 2,
            had_attachments: false,
            last_user_query_text: "continue please".into(),
            prompt_snippet: "continue please".into(),
        };
        let repeat_unsent = SendDomVerificationSnapshot {
            editor_present: true,
            has_text: true,
            user_query_count: 2,
            model_response_count: 2,
            latest_user_query_text: "continue please".into(),
            ..Default::default()
        };
        assert_eq!(
            evaluate_triple_dom_verification(&repeat_baseline, Some(&repeat_unsent)),
            MaybeSentVerdict::ConfirmedNotSent
        );

        // Dimension 2a/2b/2c: stop_visible / thinking_or_busy / model_response_count growth -> GenerationStarted.
        let dim2_stop = SendDomVerificationSnapshot {
            editor_present: true,
            has_text: true,
            stop_visible: true,
            user_query_count: 2,
            model_response_count: 2,
            ..Default::default()
        };
        assert_eq!(
            evaluate_triple_dom_verification(&baseline, Some(&dim2_stop)),
            MaybeSentVerdict::ConfirmedSent(SendConfirmEvidence::GenerationStarted)
        );
        let dim2_busy = SendDomVerificationSnapshot {
            editor_present: true,
            has_text: true,
            thinking_or_busy: true,
            user_query_count: 2,
            model_response_count: 2,
            ..Default::default()
        };
        assert_eq!(
            evaluate_triple_dom_verification(&baseline, Some(&dim2_busy)),
            MaybeSentVerdict::ConfirmedSent(SendConfirmEvidence::GenerationStarted)
        );
        let dim2_reply = SendDomVerificationSnapshot {
            editor_present: true,
            has_text: true,
            user_query_count: 2,
            model_response_count: 3,
            ..Default::default()
        };
        assert_eq!(
            evaluate_triple_dom_verification(&baseline, Some(&dim2_reply)),
            MaybeSentVerdict::ConfirmedSent(SendConfirmEvidence::GenerationStarted)
        );

        // Dimension 3: composer cleared without attachments -> ComposerCleared.
        let dim3_clear = SendDomVerificationSnapshot {
            editor_present: true,
            editor_empty: true,
            has_text: false,
            user_query_count: 2,
            model_response_count: 2,
            ..Default::default()
        };
        assert_eq!(
            evaluate_triple_dom_verification(&baseline, Some(&dim3_clear)),
            MaybeSentVerdict::ConfirmedSent(SendConfirmEvidence::ComposerCleared)
        );

        // Dimension 3 with attachments: text cleared while attachment chip still pending -> StillAmbiguous!
        let att_baseline = SendDomBaseline {
            had_attachments: true,
            ..baseline.clone()
        };
        let dim3_att_lingering = SendDomVerificationSnapshot {
            editor_present: true,
            editor_empty: true,
            has_text: false,
            pending_attachment_chips: 1,
            user_query_count: 2,
            model_response_count: 2,
            ..Default::default()
        };
        assert!(matches!(
            evaluate_triple_dom_verification(&att_baseline, Some(&dim3_att_lingering)),
            MaybeSentVerdict::StillAmbiguous { .. }
        ));
        let dim3_att_cleared = SendDomVerificationSnapshot {
            pending_attachment_chips: 0,
            ..dim3_att_lingering
        };
        assert_eq!(
            evaluate_triple_dom_verification(&att_baseline, Some(&dim3_att_cleared)),
            MaybeSentVerdict::ConfirmedSent(SendConfirmEvidence::ComposerCleared)
        );
    }

    #[test]
    fn send_state_account_relay_guard_forbids_maybe_sent_and_preserves_pre_send_and_confirmed_quota()
    {
        let quota_err = BridgeError::QuotaExhausted {
            account_id: "u0".into(),
            model: "gemini-4-neon".into(),
            reason: "limit reached".into(),
            reset_hint: None,
            cooldown_secs: 60,
        };
        let login_err = BridgeError::LoginRequired("expired".into());
        let capture_err = BridgeError::CaptureFailed("ambiguous".into());
        let timeout_err = BridgeError::Timeout("timeout".into());

        // Pre-send states allow QuotaExhausted and LoginRequired relay before emission.
        for pre in [
            SendState::Preparing,
            SendState::ReadyToSend,
            SendState::PreSendFailed {
                reason: "empty composer".into(),
            },
        ] {
            assert!(pre.allows_account_relay(&quota_err, false));
            assert!(pre.allows_account_relay(&login_err, false));
            assert!(!pre.allows_account_relay(&capture_err, false));
            assert!(!pre.allows_account_relay(&timeout_err, false));
            assert!(!pre.allows_account_relay(&quota_err, true));
        }

        // Dispatched and MaybeSent STRICTLY forbid automatic account relay for EVERY error kind.
        for ambiguous in [
            SendState::Dispatched {
                via: SendDispatchMethod::DomClick,
            },
            SendState::MaybeSent {
                via: SendDispatchMethod::DomClick,
                reason: "confirmation timed out".into(),
            },
        ] {
            assert!(!ambiguous.allows_account_relay(&quota_err, false));
            assert!(!ambiguous.allows_account_relay(&login_err, false));
            assert!(!ambiguous.allows_account_relay(&capture_err, false));
            assert!(!ambiguous.allows_account_relay(&timeout_err, false));
        }

        // ConfirmedSent permits relay ONLY on explicit server-side QuotaExhausted before any token emission.
        let confirmed = SendState::ConfirmedSent {
            evidence: SendConfirmEvidence::ComposerCleared,
        };
        assert!(confirmed.allows_account_relay(&quota_err, false));
        assert!(!confirmed.allows_account_relay(&quota_err, true));
        assert!(!confirmed.allows_account_relay(&login_err, false));
        assert!(!confirmed.allows_account_relay(&capture_err, false));
    }

    #[test]
    fn temp_chat_cdp_fallback_respects_debounce_and_active_state() {
        assert!(!should_fire_temp_chat_cdp_fallback(false, false, 0, 950));
        assert!(!should_fire_temp_chat_cdp_fallback(false, false, 949, 950));
        assert!(should_fire_temp_chat_cdp_fallback(false, false, 950, 950));
        assert!(should_fire_temp_chat_cdp_fallback(false, false, 1500, 950));
        // Never double-click when already active or already attempted.
        assert!(!should_fire_temp_chat_cdp_fallback(false, true, 950, 950));
        assert!(!should_fire_temp_chat_cdp_fallback(false, true, 2000, 950));
        assert!(!should_fire_temp_chat_cdp_fallback(true, false, 2000, 950));
    }
}
