use crate::protocol::{RectInfo, UiaCandidate, UiaNode, UiaProbeInfo};
use anyhow::{anyhow, Result};
use uiautomation::types::Handle;
use uiautomation::{UIAutomation, UIElement, UITreeWalker};

/// Inspect the UIA control tree of a target HWND on a dedicated thread (COM STA safe).
pub fn dump_uia_tree(
    hwnd: isize,
    window_title: String,
    max_depth: usize,
    max_nodes: usize,
) -> Result<UiaProbeInfo> {
    let hwnd_hex = format!("0x{:X}", hwnd as usize);
    let handle = std::thread::spawn(move || -> Result<UiaProbeInfo> {
        let automation = UIAutomation::new().map_err(|e| anyhow!("UIAutomation::new failed: {e}"))?;
        let walker = automation
            .get_control_view_walker()
            .map_err(|e| anyhow!("get_control_view_walker failed: {e}"))?;
        let root = automation
            .element_from_handle(Handle::from(hwnd))
            .map_err(|e| anyhow!("element_from_handle({hwnd_hex}) failed: {e}"))?;

        let mut visited = 0usize;
        let mut truncated = false;
        let mut candidates = Vec::new();

        let mut tree = walk_node(
            &walker,
            &root,
            0,
            max_depth,
            max_nodes,
            &mut visited,
            &mut truncated,
            &mut candidates,
        );

        // Chromium/Electron enables full web-content UIA lazily after the first UIA query.
        // If we only saw the outer window chrome (<= 25 nodes), wait briefly and walk once more.
        if visited <= 25 {
            std::thread::sleep(std::time::Duration::from_millis(400));
            visited = 0;
            truncated = false;
            candidates.clear();
            tree = walk_node(
                &walker,
                &root,
                0,
                max_depth,
                max_nodes,
                &mut visited,
                &mut truncated,
                &mut candidates,
            );
        }

        Ok(UiaProbeInfo {
            target_hwnd_hex: hwnd_hex,
            target_title: window_title,
            max_depth,
            max_nodes,
            total_nodes_visited: visited,
            truncated,
            candidates,
            tree,
        })
    });

    handle
        .join()
        .map_err(|_| anyhow!("UIA worker thread panicked"))?
}

#[allow(clippy::too_many_arguments)]
fn walk_node(
    walker: &UITreeWalker,
    element: &UIElement,
    depth: usize,
    max_depth: usize,
    max_nodes: usize,
    visited: &mut usize,
    truncated: &mut bool,
    candidates: &mut Vec<UiaCandidate>,
) -> Option<UiaNode> {
    if *visited >= max_nodes {
        *truncated = true;
        return None;
    }
    *visited += 1;

    let control_type = element
        .get_control_type()
        .map(|ct| format!("{ct:?}"))
        .unwrap_or_else(|_| "Unknown".to_string());
    let name = element.get_name().unwrap_or_default();
    let automation_id = element.get_automation_id().unwrap_or_default();
    let class_name = element.get_classname().unwrap_or_default();
    let is_enabled = element.is_enabled().unwrap_or(false);
    let is_offscreen = element.is_offscreen().unwrap_or(false);
    let rect = element.get_bounding_rectangle().ok().map(|r| RectInfo {
        left: r.get_left(),
        top: r.get_top(),
        right: r.get_right(),
        bottom: r.get_bottom(),
    });

    if let Some(role_hint) = classify_candidate(&control_type, &name, &automation_id, &class_name) {
        candidates.push(UiaCandidate {
            role_hint,
            control_type: control_type.clone(),
            name: truncate_str(&name, 120),
            automation_id: automation_id.clone(),
            class_name: class_name.clone(),
            depth,
            is_enabled,
            rect,
        });
    }

    let mut children = Vec::new();
    if depth < max_depth {
        if let Ok(first_child) = walker.get_first_child(element) {
            let mut current = first_child;
            loop {
                if *visited >= max_nodes {
                    *truncated = true;
                    break;
                }
                if let Some(child_node) = walk_node(
                    walker,
                    &current,
                    depth + 1,
                    max_depth,
                    max_nodes,
                    visited,
                    truncated,
                    candidates,
                ) {
                    children.push(child_node);
                }
                match walker.get_next_sibling(&current) {
                    Ok(next) => current = next,
                    Err(_) => break,
                }
            }
        }
    }

    Some(UiaNode {
        depth,
        control_type,
        name: truncate_str(&name, 160),
        automation_id,
        class_name,
        is_enabled,
        is_offscreen,
        rect,
        children,
    })
}

/// Heuristic tagging for observation only — never hardcodes selectors.
fn classify_candidate(
    control_type: &str,
    name: &str,
    automation_id: &str,
    class_name: &str,
) -> Option<String> {
    let ct = control_type.to_lowercase();
    let combined = format!(
        "{} {} {}",
        name.to_lowercase(),
        automation_id.to_lowercase(),
        class_name.to_lowercase()
    );

    if ct.contains("edit") || (ct.contains("document") && combined.contains("gemini")) {
        return Some("input_candidate".to_string());
    }

    if ct.contains("button") || ct.contains("menuitem") || ct.contains("hyperlink") {
        if combined.contains("send") || combined.contains("发送") || combined.contains("submit") {
            return Some("send_button_candidate".to_string());
        }
        if combined.contains("stop") || combined.contains("停止") || combined.contains("cancel") {
            return Some("stop_button_candidate".to_string());
        }
        if combined.contains("new chat")
            || combined.contains("新对话")
            || combined.contains("发起新对话")
            || combined.contains("new conversation")
        {
            return Some("new_chat_candidate".to_string());
        }
        if combined.contains("copy") || combined.contains("复制") {
            return Some("copy_button_candidate".to_string());
        }
        if combined.contains("allow")
            || combined.contains("approve")
            || combined.contains("confirm")
            || combined.contains("允许")
            || combined.contains("批准")
            || combined.contains("确认")
        {
            return Some("confirm_card_candidate".to_string());
        }
    }

    None
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let clean = s.replace('\r', " ").replace('\n', "\\n");
    if clean.chars().count() <= max_chars {
        clean
    } else {
        let mut out: String = clean.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}
