use crate::driver::{BoxFuture, Driver, DriverKind, SessionTarget, TurnState};
use crate::error::BridgeError;
use crate::platform::{
    activate_window, clipboard_get_text, clipboard_set_text, send_ctrl_a_backspace, send_ctrl_v,
    send_enter, ClipboardGuard,
};
use crate::probe::process::collect_target_processes_and_windows;
use crate::web::permissions::{
    compute_card_fingerprint, PermissionMode, FINGERPRINT_COOLDOWN_MS, MAX_AUTO_APPROVALS_PER_TURN,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use uiautomation::patterns::UIInvokePattern;
use uiautomation::types::{ControlType, Handle};
use uiautomation::{UIAutomation, UIElement, UITreeWalker};

const MAX_SCAN_DEPTH: usize = 24;
const MAX_SCAN_NODES: usize = 3500;
const STABLE_DEBOUNCE_MS: u64 = 1500;
const ANNOUNCED_DEBOUNCE_MS: u64 = 700;

#[derive(Debug, Clone, Default)]
struct TurnBaseline {
    response_ids: HashSet<String>,
    copy_button_count: usize,
    announcer_text: String,
}

#[derive(Debug, Clone)]
struct PollTracker {
    baseline: TurnBaseline,
    saw_generating: bool,
    last_text_fingerprint: String,
    last_change_at: Instant,
    sent_at: Instant,
    handled_fingerprints: HashMap<u64, Instant>,
    auto_handled_count: usize,
}

#[derive(Debug, Clone)]
struct DomSnapshot {
    web_title: String,
    response_ids: Vec<String>,
    latest_response_text: String,
    copy_button_count: usize,
    last_copy_enabled: bool,
    stop_button_visible: bool,
    processing_status_text: Option<String>,
    blocked_detail: Option<String>,
    announcer_text: String,
}

/// Windows UIA driver grounded in Stage 1 real probe selectors for `Gemini.exe` (Electron 45).
pub struct UiaDriver {
    pub hwnd: isize,
    pub window_title: String,
    pub permission_mode: PermissionMode,
    tracker: Arc<Mutex<Option<PollTracker>>>,
}

impl UiaDriver {
    /// Locate the visible official `Gemini.exe` window and construct a `UiaDriver`.
    pub fn attach_default() -> Result<Self, BridgeError> {
        Self::attach_with_permission_mode(PermissionMode::Bypass)
    }

    pub fn attach_with_permission_mode(
        permission_mode: PermissionMode,
    ) -> Result<Self, BridgeError> {
        let (_procs, windows) = collect_target_processes_and_windows("gemini")
            .map_err(BridgeError::Other)?;

        let target = windows
            .into_iter()
            .find(|w| {
                w.is_visible
                    && w.process_name
                        .as_deref()
                        .map(|n| n.eq_ignore_ascii_case("Gemini.exe"))
                        .unwrap_or(false)
            })
            .ok_or_else(|| {
                BridgeError::WindowNotFound(
                    "Visible Gemini.exe window not found. Please open Gemini desktop app."
                        .to_string(),
                )
            })?;

        info!(
            hwnd = %target.hwnd_hex,
            title = %target.title,
            permission_mode = %permission_mode.as_str(),
            "attached UIA driver to Gemini.exe"
        );

        Ok(Self {
            hwnd: target.hwnd,
            window_title: target.title,
            permission_mode,
            tracker: Arc::new(Mutex::new(None)),
        })
    }

    /// Lightweight one-shot status check for `gemini-bridge status`.
    pub async fn inspect_status(&self) -> Result<TurnState, BridgeError> {
        let hwnd = self.hwnd;
        let snap = tokio::task::spawn_blocking(move || snapshot_dom(hwnd))
            .await
            .map_err(|e| BridgeError::Other(e.into()))??;

        if let Some(detail) = snap.blocked_detail {
            return Ok(TurnState::Blocked {
                reason: "confirm_required".to_string(),
                detail,
            });
        }
        if snap.stop_button_visible || snap.processing_status_text.is_some() {
            return Ok(TurnState::Generating);
        }
        Ok(TurnState::Idle)
    }
}

impl Driver for UiaDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Uia
    }

    fn switch_or_new_session<'a>(
        &'a self,
        target: SessionTarget,
    ) -> BoxFuture<'a, Result<String, BridgeError>> {
        let hwnd = self.hwnd;
        let default_title = self.window_title.clone();

        Box::pin(async move {
            match target {
                SessionTarget::Current => {
                    let snap = tokio::task::spawn_blocking(move || snapshot_dom(hwnd))
                        .await
                        .map_err(|e| BridgeError::Other(e.into()))??;
                    Ok(if snap.web_title.is_empty() {
                        default_title
                    } else {
                        snap.web_title
                    })
                }
                SessionTarget::NewChat { task_mode, folder } => {
                    tokio::task::spawn_blocking(move || {
                        trigger_new_chat(hwnd, task_mode, folder.as_deref())
                    })
                    .await
                    .map_err(|e| BridgeError::Other(e.into()))?
                }
                SessionTarget::Title(title) => {
                    tokio::task::spawn_blocking(move || switch_sidebar_session(hwnd, &title))
                        .await
                        .map_err(|e| BridgeError::Other(e.into()))?
                }
            }
        })
    }

    fn send_prompt<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<(), BridgeError>> {
        let hwnd = self.hwnd;
        let prompt_owned = prompt.to_string();
        let tracker_arc = Arc::clone(&self.tracker);

        Box::pin(async move {
            let baseline =
                tokio::task::spawn_blocking(move || -> Result<TurnBaseline, BridgeError> {
                    // 1. Capture baseline snapshot and pre-check for an active confirmation card.
                    let snap = snapshot_dom(hwnd)?;
                    if let Some(detail) = snap.blocked_detail {
                        return Err(BridgeError::Blocked {
                            reason: "confirm_required".to_string(),
                            detail,
                        });
                    }

                    let baseline = TurnBaseline {
                        response_ids: snap.response_ids.into_iter().collect(),
                        copy_button_count: snap.copy_button_count,
                        announcer_text: snap.announcer_text,
                    };

                    // 2. Activate Gemini window and focus the Quill editor (`ql-editor`).
                    activate_window(hwnd);
                    std::thread::sleep(Duration::from_millis(180));

                    let (automation, walker, web_root) = open_web_root(hwnd)?;
                    let _keep_alive = automation;
                    let editor = find_prompt_editor(&walker, &web_root).ok_or_else(|| {
                        BridgeError::WindowNotFound(
                            "Prompt input box (ql-editor) not found in Gemini window".to_string(),
                        )
                    })?;

                    if let Err(e) = editor.set_focus() {
                        debug!(error = %e, "editor.set_focus failed, falling back to click");
                        let _ = editor.click();
                    } else {
                        let _ = editor.click();
                    }
                    std::thread::sleep(Duration::from_millis(120));

                    // 3. Clear any leftover draft and paste prompt via clipboard (protecting user clipboard).
                    let _clipboard_guard = ClipboardGuard::backup();
                    send_ctrl_a_backspace().map_err(BridgeError::Other)?;
                    std::thread::sleep(Duration::from_millis(60));

                    clipboard_set_text(&prompt_owned).map_err(BridgeError::Other)?;
                    std::thread::sleep(Duration::from_millis(60));
                    send_ctrl_v().map_err(BridgeError::Other)?;
                    std::thread::sleep(Duration::from_millis(250));

                    // 4. Prefer clicking the explicit Send button in `trailing-actions-wrapper`; fallback to Enter.
                    if let Some(send_btn) = find_send_button(&walker, &web_root) {
                        debug!("clicking detected send button");
                        invoke_or_click(&send_btn);
                    } else {
                        debug!("send button not found by name, pressing Enter");
                        send_enter().map_err(BridgeError::Other)?;
                    }

                    // Wait briefly so Ctrl+V is fully consumed before ClipboardGuard restores original clipboard.
                    std::thread::sleep(Duration::from_millis(120));
                    Ok(baseline)
                })
                .await
                .map_err(|e| BridgeError::Other(e.into()))??;

            let now = Instant::now();
            let mut guard = tracker_arc.lock().unwrap();
            *guard = Some(PollTracker {
                baseline,
                saw_generating: false,
                last_text_fingerprint: String::new(),
                last_change_at: now,
                sent_at: now,
                handled_fingerprints: HashMap::new(),
                auto_handled_count: 0,
            });
            Ok(())
        })
    }

    fn poll_state<'a>(&'a self) -> BoxFuture<'a, Result<TurnState, BridgeError>> {
        let hwnd = self.hwnd;
        let perm_mode = self.permission_mode;
        let tracker_arc = Arc::clone(&self.tracker);

        Box::pin(async move {
            let snap = tokio::task::spawn_blocking(move || snapshot_dom(hwnd))
                .await
                .map_err(|e| BridgeError::Other(e.into()))??;

            if let Some(detail) = snap.blocked_detail {
                match perm_mode {
                    PermissionMode::Bypass | PermissionMode::Deny => {
                        let want_allow = perm_mode == PermissionMode::Bypass;
                        let fp = compute_card_fingerprint(0, "uia_card", &detail);
                        let should_click = {
                            let mut guard = tracker_arc.lock().unwrap();
                            if let Some(tracker) = guard.as_mut() {
                                let cooling = tracker
                                    .handled_fingerprints
                                    .get(&fp)
                                    .map(|ts| {
                                        ts.elapsed()
                                            < Duration::from_millis(FINGERPRINT_COOLDOWN_MS)
                                    })
                                    .unwrap_or(false);
                                if cooling {
                                    None
                                } else if tracker.auto_handled_count >= MAX_AUTO_APPROVALS_PER_TURN
                                {
                                    return Ok(TurnState::Blocked {
                                        reason: "permission_circuit_breaker".to_string(),
                                        detail: format!(
                                            "Exceeded {} auto-handled permission cards: {}",
                                            MAX_AUTO_APPROVALS_PER_TURN, detail
                                        ),
                                    });
                                } else {
                                    tracker.handled_fingerprints.insert(fp, Instant::now());
                                    tracker.auto_handled_count += 1;
                                    tracker.last_change_at = Instant::now();
                                    Some(tracker.auto_handled_count)
                                }
                            } else {
                                None
                            }
                        };

                        if let Some(idx) = should_click {
                            let clicked = tokio::task::spawn_blocking(move || {
                                click_uia_permission_button(hwnd, want_allow)
                            })
                            .await
                            .unwrap_or(false);
                            info!(
                                mode = %perm_mode.as_str(),
                                want_allow,
                                clicked,
                                step = idx,
                                "⚡ UIA permission card auto-handled"
                            );
                        }
                        return Ok(TurnState::Generating);
                    }
                    PermissionMode::FailFast | PermissionMode::Project => {
                        return Ok(TurnState::Blocked {
                            reason: "confirm_required".to_string(),
                            detail,
                        });
                    }
                }
            }

            let mut guard = tracker_arc.lock().unwrap();
            let Some(tracker) = guard.as_mut() else {
                return Ok(TurnState::Idle);
            };

            let has_new_response = snap
                .response_ids
                .iter()
                .any(|id| !tracker.baseline.response_ids.contains(id))
                || snap.copy_button_count > tracker.baseline.copy_button_count;

            let is_actively_generating =
                snap.stop_button_visible || snap.processing_status_text.is_some();

            if is_actively_generating {
                tracker.saw_generating = true;
                if snap.latest_response_text != tracker.last_text_fingerprint {
                    tracker.last_text_fingerprint = snap.latest_response_text;
                    tracker.last_change_at = Instant::now();
                }
                return Ok(TurnState::Generating);
            }

            if has_new_response {
                tracker.saw_generating = true;
                if snap.latest_response_text != tracker.last_text_fingerprint {
                    tracker.last_text_fingerprint = snap.latest_response_text;
                    tracker.last_change_at = Instant::now();
                    return Ok(TurnState::Generating);
                }

                let announced_replied = (snap.announcer_text.contains("已回复")
                    || snap.announcer_text.to_lowercase().contains("replied"))
                    && snap.announcer_text != tracker.baseline.announcer_text;

                let required_stable_ms = if announced_replied {
                    ANNOUNCED_DEBOUNCE_MS
                } else {
                    STABLE_DEBOUNCE_MS
                };

                if snap.last_copy_enabled
                    && tracker.last_change_at.elapsed() >= Duration::from_millis(required_stable_ms)
                {
                    return Ok(TurnState::Completed);
                }
                return Ok(TurnState::Generating);
            }

            if tracker.sent_at.elapsed() < Duration::from_secs(2) {
                Ok(TurnState::Sending)
            } else {
                Ok(TurnState::Generating)
            }
        })
    }

    fn capture_last_reply<'a>(&'a self) -> BoxFuture<'a, Result<String, BridgeError>> {
        let hwnd = self.hwnd;
        Box::pin(async move {
            tokio::task::spawn_blocking(move || capture_reply_via_copy_or_fallback(hwnd))
                .await
                .map_err(|e| BridgeError::Other(e.into()))?
        })
    }
}

fn trigger_new_chat(
    hwnd: isize,
    task_mode: bool,
    folder: Option<&str>,
) -> Result<String, BridgeError> {
    activate_window(hwnd);
    std::thread::sleep(Duration::from_millis(150));

    let (automation, walker, web_root) = open_web_root(hwnd)?;
    let _keep = automation;

    let mut visited = 0usize;
    let btn = find_first_matching(&walker, &web_root, 0, &mut visited, &|el| {
        let ct = el.get_control_type().ok();
        if !matches!(ct, Some(ControlType::Hyperlink) | Some(ControlType::Button)) {
            return false;
        }
        if !el.is_enabled().unwrap_or(false) {
            return false;
        }
        let name = el.get_name().unwrap_or_default();
        let cls = el.get_classname().unwrap_or_default();
        let lower = name.to_lowercase();
        cls.contains("side-nav-sparkle-button")
            || name == "发起新对话"
            || name.contains("发起新对话")
            || lower == "new chat"
            || lower.contains("new chat")
    })
    .ok_or_else(|| {
        BridgeError::WindowNotFound("New Chat button ('发起新对话') not found".to_string())
    })?;

    info!("clicking New Chat control");
    invoke_or_click(&btn);

    // Wait until chat history clears and prompt editor is ready (up to 4s).
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(200));
        if let Ok(snap) = snapshot_dom(hwnd) {
            if snap.response_ids.is_empty() {
                break;
            }
        }
    }

    let need_task_mode = task_mode || folder.is_some();
    if need_task_mode {
        switch_to_task_mode(hwnd)?;
    }

    if let Some(target_folder) = folder {
        let selected = select_task_folder(hwnd, target_folder)?;
        return Ok(format!("new-chat:task:{selected}"));
    }

    Ok(if need_task_mode {
        "new-chat:task".to_string()
    } else {
        "new-chat".to_string()
    })
}

fn switch_to_task_mode(hwnd: isize) -> Result<(), BridgeError> {
    let (automation, walker, web_root) = open_web_root(hwnd)?;
    let _keep = automation;

    // If folder picker is already visible, we are already in Task mode.
    if find_folder_picker_button(&walker, &web_root).is_some() {
        debug!("already in Task mode (folder picker visible)");
        return Ok(());
    }

    let mut visited = 0usize;
    let task_btn = find_first_matching(&walker, &web_root, 0, &mut visited, &|el| {
        if !el.is_enabled().unwrap_or(false) {
            return false;
        }
        let ct = el.get_control_type().ok();
        if !matches!(
            ct,
            Some(ControlType::Button) | Some(ControlType::RadioButton) | Some(ControlType::TabItem)
        ) {
            return false;
        }
        let name = el.get_name().unwrap_or_default();
        let trimmed = name.trim();
        let lower = trimmed.to_lowercase();
        trimmed == "任务" || lower == "task" || lower == "tasks"
    })
    .ok_or_else(|| {
        BridgeError::WindowNotFound("Task mode toggle button ('任务') not found".to_string())
    })?;

    info!("switching new chat to Task mode ('任务')");
    invoke_or_click(&task_btn);

    // Wait until the folder picker button appears (up to 2.5s).
    for _ in 0..12 {
        std::thread::sleep(Duration::from_millis(200));
        if let Ok((_auto, w, root)) = open_web_root(hwnd) {
            if find_folder_picker_button(&w, &root).is_some() {
                return Ok(());
            }
        }
    }

    Ok(())
}

fn find_folder_picker_button(walker: &UITreeWalker, root: &UIElement) -> Option<UIElement> {
    let mut visited = 0usize;
    find_first_matching(walker, root, 0, &mut visited, &|el| {
        if let Ok(ControlType::Button) = el.get_control_type() {
            if !el.is_enabled().unwrap_or(false) {
                return false;
            }
            let cls = el.get_classname().unwrap_or_default();
            let name = el.get_name().unwrap_or_default();
            let lower = name.to_lowercase();
            if cls.contains("clear-folder-button") || name.contains("移除") || lower.contains("remove")
            {
                return false;
            }
            return cls.contains("folder-chip")
                || name.trim() == "文件夹"
                || name.contains("选择文件夹")
                || lower == "folder"
                || lower.contains("select folder");
        }
        false
    })
}

fn select_task_folder(hwnd: isize, target_folder: &str) -> Result<String, BridgeError> {
    let target_lower = target_folder.trim().to_lowercase();
    let target_basename = std::path::Path::new(target_folder)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(target_folder)
        .to_lowercase();

    let (automation, walker, web_root) = open_web_root(hwnd)?;
    let _keep = automation;

    let picker = find_folder_picker_button(&walker, &web_root).ok_or_else(|| {
        BridgeError::WindowNotFound(
            "Folder picker button ('文件夹') not found in Task mode".to_string(),
        )
    })?;

    let current_name = picker.get_name().unwrap_or_default();
    let current_lower = current_name.trim().to_lowercase();
    if !current_lower.is_empty()
        && current_lower != "文件夹"
        && current_lower != "folder"
        && (current_lower == target_lower || current_lower == target_basename)
    {
        info!(folder = %current_name, "requested folder is already selected");
        return Ok(current_name);
    }

    info!(target = %target_folder, "opening Task mode folder dropdown");
    invoke_or_click(&picker);
    std::thread::sleep(Duration::from_millis(400));

    // Re-open root to inspect the newly rendered Angular CDK overlay menu.
    let (_auto2, walker2, web_root2) = open_web_root(hwnd)?;
    let mut visited = 0usize;
    let folder_item = find_first_matching(&walker2, &web_root2, 0, &mut visited, &|el| {
        let ct = el.get_control_type().ok();
        if !matches!(
            ct,
            Some(ControlType::Button) | Some(ControlType::MenuItem) | Some(ControlType::ListItem)
        ) {
            return false;
        }
        if !el.is_enabled().unwrap_or(false) {
            return false;
        }
        let cls = el.get_classname().unwrap_or_default();
        if cls.contains("folder-chip") || cls.contains("clear-folder-button") {
            return false;
        }
        let name = el.get_name().unwrap_or_default();
        let trimmed = name.trim();
        let lower = trimmed.to_lowercase();
        if trimmed.contains("添加新文件夹")
            || trimmed.contains("搜索文件夹")
            || lower.contains("add new folder")
            || lower.contains("search folder")
        {
            return false;
        }
        if lower == target_lower
            || lower == target_basename
            || lower.contains(&target_lower)
            || (!target_basename.is_empty() && lower.contains(&target_basename))
        {
            return true;
        }
        // Fallback: check concatenated child text inside the menu item (name + path subtitle).
        let text = collect_text_under(&walker2, el, 0).to_lowercase();
        !text.is_empty()
            && !text.contains("添加新文件夹")
            && (text.contains(&target_lower)
                || (!target_basename.is_empty() && text.contains(&target_basename)))
    })
    .ok_or_else(|| {
        BridgeError::WindowNotFound(format!(
            "Folder '{}' not found in Gemini Task mode folder dropdown",
            target_folder
        ))
    })?;

    info!(target = %target_folder, "clicking folder item in dropdown");
    invoke_or_click(&folder_item);
    std::thread::sleep(Duration::from_millis(350));

    Ok(target_folder.to_string())
}

fn switch_sidebar_session(hwnd: isize, target_title: &str) -> Result<String, BridgeError> {
    activate_window(hwnd);
    std::thread::sleep(Duration::from_millis(150));

    let (automation, walker, web_root) = open_web_root(hwnd)?;
    let _keep = automation;

    // Ensure sidebar is open if "近期对话" / "Recent" container isn't visible.
    let mut visited = 0usize;
    let mut recent_group = find_recent_chats_group(&walker, &web_root, &mut visited);

    if recent_group.is_none() {
        let mut toggle_visited = 0usize;
        if let Some(open_btn) = find_first_matching(&walker, &web_root, 0, &mut toggle_visited, &|el| {
            if let Ok(ControlType::Button) = el.get_control_type() {
                let name = el.get_name().unwrap_or_default();
                let lower = name.to_lowercase();
                let aid = el.get_automation_id().unwrap_or_default();
                if aid == "btn-menu" || name.contains("关闭边栏") || lower.contains("close") {
                    return false;
                }
                return name.contains("打开边栏")
                    || name.contains("展开边栏")
                    || name.contains("主菜单")
                    || lower.contains("open sidebar")
                    || lower.contains("expand menu")
                    || lower.contains("main menu");
            }
            false
        }) {
            debug!("expanding collapsed sidebar to locate session");
            invoke_or_click(&open_btn);
            std::thread::sleep(Duration::from_millis(450));
            let mut retry_visited = 0usize;
            recent_group = find_recent_chats_group(&walker, &web_root, &mut retry_visited);
        }
    }

    let search_root = recent_group.unwrap_or(web_root);
    let target_lower = target_title.to_lowercase();

    let mut exact_match: Option<(UIElement, String)> = None;
    let mut partial_match: Option<(UIElement, String)> = None;
    let mut scan_visited = 0usize;
    find_session_item(
        &walker,
        &search_root,
        0,
        &mut scan_visited,
        &target_lower,
        &mut exact_match,
        &mut partial_match,
    );

    let (item_el, matched_name) = exact_match.or(partial_match).ok_or_else(|| {
        BridgeError::WindowNotFound(format!(
            "Session '{}' not found in Gemini sidebar",
            target_title
        ))
    })?;

    info!(session = %matched_name, "switching to sidebar session");
    invoke_or_click(&item_el);

    // Wait briefly for navigation to settle.
    for _ in 0..15 {
        std::thread::sleep(Duration::from_millis(200));
        if let Ok(snap) = snapshot_dom(hwnd) {
            if snap.web_title.to_lowercase().contains(&target_lower) {
                return Ok(matched_name);
            }
        }
    }

    Ok(matched_name)
}

fn find_recent_chats_group(
    walker: &UITreeWalker,
    root: &UIElement,
    visited: &mut usize,
) -> Option<UIElement> {
    find_first_matching(walker, root, 0, visited, &|el| {
        if let Ok(ControlType::Group) = el.get_control_type() {
            let name = el.get_name().unwrap_or_default();
            let lower = name.to_lowercase();
            return name == "近期对话" || lower == "recent" || lower == "recent chats";
        }
        false
    })
}

fn find_session_item(
    walker: &UITreeWalker,
    el: &UIElement,
    depth: usize,
    visited: &mut usize,
    target_lower: &str,
    exact: &mut Option<(UIElement, String)>,
    partial: &mut Option<(UIElement, String)>,
) {
    if exact.is_some() || depth > 8 || *visited > 600 {
        return;
    }
    *visited += 1;

    if let Ok(ControlType::Hyperlink | ControlType::ListItem | ControlType::Button) =
        el.get_control_type()
    {
        let name = el.get_name().unwrap_or_default();
        let trimmed = name.trim();
        let lower = trimmed.to_lowercase();
        if !trimmed.is_empty() && !trimmed.contains("更多选项") && !lower.contains("more options") {
            if lower == target_lower {
                *exact = Some((el.clone(), trimmed.to_string()));
                return;
            } else if partial.is_none() && lower.contains(target_lower) {
                *partial = Some((el.clone(), trimmed.to_string()));
            }
        }
    }

    if let Ok(child) = walker.get_first_child(el) {
        let mut cur = child;
        loop {
            find_session_item(walker, &cur, depth + 1, visited, target_lower, exact, partial);
            if exact.is_some() {
                return;
            }
            match walker.get_next_sibling(&cur) {
                Ok(next) => cur = next,
                Err(_) => break,
            }
        }
    }
}

fn open_web_root(hwnd: isize) -> Result<(UIAutomation, UITreeWalker, UIElement), BridgeError> {
    let automation = UIAutomation::new()
        .map_err(|e| BridgeError::Other(anyhow::anyhow!("UIAutomation::new failed: {e}")))?;
    let walker = automation
        .get_control_view_walker()
        .map_err(|e| BridgeError::Other(anyhow::anyhow!("get_control_view_walker failed: {e}")))?;
    let window_root = automation
        .element_from_handle(Handle::from(hwnd))
        .map_err(|e| BridgeError::WindowNotFound(format!("element_from_handle failed: {e}")))?;

    let mut best_doc: Option<UIElement> = None;
    let mut visited = 0usize;
    find_root_web_area(&walker, &window_root, 0, &mut visited, &mut best_doc);

    let web_root = best_doc.unwrap_or(window_root);
    Ok((automation, walker, web_root))
}

fn find_root_web_area(
    walker: &UITreeWalker,
    el: &UIElement,
    depth: usize,
    visited: &mut usize,
    out: &mut Option<UIElement>,
) {
    if out.is_some() || depth > 12 || *visited > 200 {
        return;
    }
    *visited += 1;

    if let Ok(ControlType::Document) = el.get_control_type() {
        let aid = el.get_automation_id().unwrap_or_default();
        let name = el.get_name().unwrap_or_default();
        if aid == "RootWebArea" && !name.is_empty() {
            *out = Some(el.clone());
            return;
        }
    }

    if let Ok(child) = walker.get_first_child(el) {
        let mut cur = child;
        loop {
            find_root_web_area(walker, &cur, depth + 1, visited, out);
            if out.is_some() {
                return;
            }
            match walker.get_next_sibling(&cur) {
                Ok(next) => cur = next,
                Err(_) => break,
            }
        }
    }
}

fn find_prompt_editor(walker: &UITreeWalker, root: &UIElement) -> Option<UIElement> {
    let mut visited = 0usize;
    find_first_matching(walker, root, 0, &mut visited, &|el| {
        if let Ok(ControlType::Edit) = el.get_control_type() {
            let cls = el.get_classname().unwrap_or_default();
            let name = el.get_name().unwrap_or_default();
            return cls.contains("ql-editor")
                || name.contains("输入提示")
                || name.to_lowercase().contains("prompt")
                || name.to_lowercase().contains("ask gemini");
        }
        false
    })
}

fn find_send_button(walker: &UITreeWalker, root: &UIElement) -> Option<UIElement> {
    let mut visited = 0usize;
    let trailing = find_first_matching(walker, root, 0, &mut visited, &|el| {
        el.get_classname()
            .unwrap_or_default()
            .contains("trailing-actions-wrapper")
    })?;

    let mut sub_visited = 0usize;
    find_first_matching(walker, &trailing, 0, &mut sub_visited, &|el| {
        if let Ok(ControlType::Button) = el.get_control_type() {
            if !el.is_enabled().unwrap_or(false) {
                return false;
            }
            let name = el.get_name().unwrap_or_default();
            let lower = name.to_lowercase();
            return name.contains("发送")
                || name.contains("提交")
                || lower.contains("send")
                || lower.contains("submit");
        }
        false
    })
}

fn find_first_matching<F>(
    walker: &UITreeWalker,
    el: &UIElement,
    depth: usize,
    visited: &mut usize,
    pred: &F,
) -> Option<UIElement>
where
    F: Fn(&UIElement) -> bool,
{
    if depth > MAX_SCAN_DEPTH || *visited >= MAX_SCAN_NODES {
        return None;
    }
    *visited += 1;

    if pred(el) {
        return Some(el.clone());
    }

    if let Ok(child) = walker.get_first_child(el) {
        let mut cur = child;
        loop {
            if let Some(hit) = find_first_matching(walker, &cur, depth + 1, visited, pred) {
                return Some(hit);
            }
            match walker.get_next_sibling(&cur) {
                Ok(next) => cur = next,
                Err(_) => break,
            }
        }
    }
    None
}

fn snapshot_dom(hwnd: isize) -> Result<DomSnapshot, BridgeError> {
    let (automation, walker, web_root) = open_web_root(hwnd)?;
    let _keep = automation;

    let web_title = web_root.get_name().unwrap_or_default();
    let mut response_ids = Vec::new();
    let mut latest_response_el: Option<UIElement> = None;
    let mut copy_button_count = 0usize;
    let mut last_copy_enabled = false;
    let mut stop_button_visible = false;
    let mut processing_status_text: Option<String> = None;
    let mut blocked_detail: Option<String> = None;
    let mut announcer_text = String::new();

    let mut visited = 0usize;
    walk_snapshot(
        &walker,
        &web_root,
        0,
        &mut visited,
        false,
        &mut response_ids,
        &mut latest_response_el,
        &mut copy_button_count,
        &mut last_copy_enabled,
        &mut stop_button_visible,
        &mut processing_status_text,
        &mut blocked_detail,
        &mut announcer_text,
    );

    let latest_response_text = latest_response_el
        .map(|el| collect_text_under(&walker, &el, 0))
        .unwrap_or_default();

    Ok(DomSnapshot {
        web_title,
        response_ids,
        latest_response_text,
        copy_button_count,
        last_copy_enabled,
        stop_button_visible,
        processing_status_text,
        blocked_detail,
        announcer_text,
    })
}

#[allow(clippy::too_many_arguments)]
fn walk_snapshot(
    walker: &UITreeWalker,
    el: &UIElement,
    depth: usize,
    visited: &mut usize,
    in_trailing_actions: bool,
    response_ids: &mut Vec<String>,
    latest_response_el: &mut Option<UIElement>,
    copy_button_count: &mut usize,
    last_copy_enabled: &mut bool,
    stop_button_visible: &mut bool,
    processing_status_text: &mut Option<String>,
    blocked_detail: &mut Option<String>,
    announcer_text: &mut String,
) {
    if depth > MAX_SCAN_DEPTH || *visited >= MAX_SCAN_NODES {
        return;
    }
    *visited += 1;

    let ct = el.get_control_type().ok();
    let name = el.get_name().unwrap_or_default();
    let aid = el.get_automation_id().unwrap_or_default();
    let cls = el.get_classname().unwrap_or_default();
    let enabled = el.is_enabled().unwrap_or(false);

    if name == "侧边导航栏" || cls.contains("sidenav-with-history-container") {
        return;
    }

    if aid == "cdk-live-announcer-0" {
        *announcer_text = collect_text_under(walker, el, 0);
        return;
    }

    if aid.starts_with("model-response-message-content") {
        response_ids.push(aid.clone());
        *latest_response_el = Some(el.clone());
    }

    if cls.contains("gem-banner-container") {
        let banner_text = collect_text_under(walker, el, 0);
        if has_confirm_action_button(walker, el, 0) {
            *blocked_detail = Some(if banner_text.is_empty() {
                "Confirmation card detected".to_string()
            } else {
                banner_text
            });
        }
    }

    if matches!(ct, Some(ControlType::StatusBar)) && cls.contains("processing-state") {
        if name.contains("正在等待你输入") || name.to_lowercase().contains("waiting for") {
            if blocked_detail.is_none() {
                *blocked_detail = Some(name.clone());
            }
        } else if !name.is_empty() {
            *processing_status_text = Some(name.clone());
        }
    }

    let now_in_trailing = in_trailing_actions || cls.contains("trailing-actions-wrapper");

    if matches!(ct, Some(ControlType::Button)) {
        if is_reply_copy_button(&name) {
            *copy_button_count += 1;
            *last_copy_enabled = enabled;
        }
        if now_in_trailing && is_stop_button(&name, &cls) && enabled {
            *stop_button_visible = true;
        }
    }

    if let Ok(child) = walker.get_first_child(el) {
        let mut cur = child;
        loop {
            walk_snapshot(
                walker,
                &cur,
                depth + 1,
                visited,
                now_in_trailing,
                response_ids,
                latest_response_el,
                copy_button_count,
                last_copy_enabled,
                stop_button_visible,
                processing_status_text,
                blocked_detail,
                announcer_text,
            );
            match walker.get_next_sibling(&cur) {
                Ok(next) => cur = next,
                Err(_) => break,
            }
        }
    }
}

fn is_reply_copy_button(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed == "复制" || trimmed == "复制回复" {
        return true;
    }
    let lower = trimmed.to_lowercase();
    lower == "copy" || lower == "copy response"
}

fn is_stop_button(name: &str, cls: &str) -> bool {
    let lower = name.to_lowercase();
    name.contains("停止")
        || lower.contains("stop")
        || cls.to_lowercase().contains("stop-icon")
}

fn is_allow_button_name(name: &str) -> bool {
    let trimmed = name.trim();
    let lower = trimmed.to_lowercase();
    trimmed == "允许"
        || trimmed == "批准"
        || trimmed == "确认"
        || trimmed == "继续"
        || lower == "allow"
        || lower == "approve"
        || lower == "confirm"
        || lower == "continue"
}

fn is_deny_button_name(name: &str) -> bool {
    let trimmed = name.trim();
    let lower = trimmed.to_lowercase();
    trimmed == "跳过"
        || trimmed == "拒绝"
        || trimmed == "取消"
        || lower == "skip"
        || lower == "deny"
        || lower == "cancel"
}

fn click_uia_permission_button(hwnd: isize, want_allow: bool) -> bool {
    let Ok((automation, walker, web_root)) = open_web_root(hwnd) else {
        return false;
    };
    let _keep = automation;
    let mut visited = 0usize;
    let mut latest_match: Option<UIElement> = None;

    fn scan_latest(
        walker: &UITreeWalker,
        el: &UIElement,
        depth: usize,
        visited: &mut usize,
        in_banner: bool,
        want_allow: bool,
        latest: &mut Option<UIElement>,
    ) {
        if depth > MAX_SCAN_DEPTH || *visited >= MAX_SCAN_NODES {
            return;
        }
        *visited += 1;
        let cls = el.get_classname().unwrap_or_default();
        let name = el.get_name().unwrap_or_default();
        if name == "侧边导航栏" || cls.contains("sidenav-with-history-container") {
            return;
        }
        let now_banner = in_banner || cls.contains("gem-banner-container");
        if now_banner {
            if let Ok(ControlType::Button) = el.get_control_type() {
                if el.is_enabled().unwrap_or(false) {
                    let hit = if want_allow {
                        is_allow_button_name(&name)
                    } else {
                        is_deny_button_name(&name)
                    };
                    if hit {
                        *latest = Some(el.clone());
                    }
                }
            }
        }
        if let Ok(child) = walker.get_first_child(el) {
            let mut cur = child;
            loop {
                scan_latest(
                    walker,
                    &cur,
                    depth + 1,
                    visited,
                    now_banner,
                    want_allow,
                    latest,
                );
                match walker.get_next_sibling(&cur) {
                    Ok(next) => cur = next,
                    Err(_) => break,
                }
            }
        }
    }

    scan_latest(
        &walker,
        &web_root,
        0,
        &mut visited,
        false,
        want_allow,
        &mut latest_match,
    );

    if let Some(btn) = latest_match {
        invoke_or_click(&btn);
        true
    } else {
        false
    }
}

fn has_confirm_action_button(walker: &UITreeWalker, el: &UIElement, depth: usize) -> bool {
    if depth > 6 {
        return false;
    }
    if let Ok(ControlType::Button) = el.get_control_type() {
        if el.is_enabled().unwrap_or(false) {
            let name = el.get_name().unwrap_or_default();
            if is_allow_button_name(&name) {
                return true;
            }
        }
    }
    if let Ok(child) = walker.get_first_child(el) {
        let mut cur = child;
        loop {
            if has_confirm_action_button(walker, &cur, depth + 1) {
                return true;
            }
            match walker.get_next_sibling(&cur) {
                Ok(next) => cur = next,
                Err(_) => break,
            }
        }
    }
    false
}

fn collect_text_under(walker: &UITreeWalker, el: &UIElement, depth: usize) -> String {
    let mut parts = Vec::new();
    collect_text_recursive(walker, el, depth, &mut parts, &mut 0);
    parts.join("\n")
}

fn collect_text_recursive(
    walker: &UITreeWalker,
    el: &UIElement,
    depth: usize,
    parts: &mut Vec<String>,
    visited: &mut usize,
) {
    if depth > 14 || *visited > 600 {
        return;
    }
    *visited += 1;

    if let Ok(ControlType::Text) = el.get_control_type() {
        let name = el.get_name().unwrap_or_default();
        if !name.trim().is_empty() {
            parts.push(name);
        }
    }

    if let Ok(child) = walker.get_first_child(el) {
        let mut cur = child;
        loop {
            collect_text_recursive(walker, &cur, depth + 1, parts, visited);
            match walker.get_next_sibling(&cur) {
                Ok(next) => cur = next,
                Err(_) => break,
            }
        }
    }
}

fn capture_reply_via_copy_or_fallback(hwnd: isize) -> Result<String, BridgeError> {
    let (automation, walker, web_root) = open_web_root(hwnd)?;
    let _keep = automation;

    let mut copy_buttons = Vec::new();
    let mut latest_response_el: Option<UIElement> = None;
    let mut visited = 0usize;
    collect_copy_buttons_and_last_response(
        &walker,
        &web_root,
        0,
        &mut visited,
        &mut copy_buttons,
        &mut latest_response_el,
    );

    if let Some(copy_btn) = copy_buttons
        .into_iter()
        .rev()
        .find(|b| b.is_enabled().unwrap_or(false))
    {
        let _clipboard_guard = ClipboardGuard::backup();
        let sentinel = format!("__GEMINI_BRIDGE_SENTINEL_{}__", std::process::id());
        if let Err(e) = clipboard_set_text(&sentinel) {
            warn!(error = %e, "failed to seed clipboard sentinel before clicking Copy");
        } else {
            invoke_or_click(&copy_btn);
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(100));
                if let Ok(Some(text)) = clipboard_get_text() {
                    if text != sentinel && !text.trim().is_empty() {
                        return Ok(text.replace("\r\n", "\n"));
                    }
                }
            }
            warn!("Copy button clicked but clipboard did not update within 2s; falling back to UIA text nodes");
        }
    } else {
        warn!("No enabled reply Copy button found; falling back to UIA text nodes");
    }

    if let Some(resp_el) = latest_response_el {
        let text = collect_text_under(&walker, &resp_el, 0);
        if !text.trim().is_empty() {
            return Ok(text.replace("\r\n", "\n"));
        }
    }

    Err(BridgeError::CaptureFailed(
        "Unable to capture latest reply via Copy button or UIA text fallback".to_string(),
    ))
}

fn collect_copy_buttons_and_last_response(
    walker: &UITreeWalker,
    el: &UIElement,
    depth: usize,
    visited: &mut usize,
    copy_buttons: &mut Vec<UIElement>,
    latest_response_el: &mut Option<UIElement>,
) {
    if depth > MAX_SCAN_DEPTH || *visited >= MAX_SCAN_NODES {
        return;
    }
    *visited += 1;

    let name = el.get_name().unwrap_or_default();
    let cls = el.get_classname().unwrap_or_default();
    let aid = el.get_automation_id().unwrap_or_default();

    if name == "侧边导航栏" || cls.contains("sidenav-with-history-container") {
        return;
    }

    if aid.starts_with("model-response-message-content") {
        *latest_response_el = Some(el.clone());
    }

    if let Ok(ControlType::Button) = el.get_control_type() {
        if is_reply_copy_button(&name) {
            copy_buttons.push(el.clone());
        }
    }

    if let Ok(child) = walker.get_first_child(el) {
        let mut cur = child;
        loop {
            collect_copy_buttons_and_last_response(
                walker,
                &cur,
                depth + 1,
                visited,
                copy_buttons,
                latest_response_el,
            );
            match walker.get_next_sibling(&cur) {
                Ok(next) => cur = next,
                Err(_) => break,
            }
        }
    }
}

fn invoke_or_click(el: &UIElement) {
    if let Ok(pattern) = el.get_pattern::<UIInvokePattern>() {
        if pattern.invoke().is_ok() {
            return;
        }
    }
    let _ = el.click();
}
