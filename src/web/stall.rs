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
}
