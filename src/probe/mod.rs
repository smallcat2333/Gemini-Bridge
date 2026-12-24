pub mod framework;
pub mod process;
pub mod uia_dump;

use crate::cli::ProbeArgs;
use crate::protocol::{
    now_unix_ts, CdpEndpoint, CdpProbeInfo, CdpTargetSummary, ProbeReport, UiaNode,
};
use anyhow::Result;
use serde_json::Value;
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

pub async fn run_probe(args: &ProbeArgs) -> Result<ProbeReport> {
    let filter = args.filter.as_deref().unwrap_or("gemini").to_string();
    info!(filter = %filter, "starting Gemini desktop probe");

    let (matched_processes, matched_windows) =
        process::collect_target_processes_and_windows(&filter)?;

    let framework_info = framework::detect_framework(&matched_processes, &matched_windows);
    let cdp_info = probe_cdp(&matched_processes).await;

    let mut notes = Vec::new();

    // Pick primary visible window for UIA inspection
    let target_window = matched_windows
        .iter()
        .find(|w| w.is_visible && !w.title.is_empty())
        .or_else(|| matched_windows.first());

    let uia_info = if let Some(win) = target_window {
        info!(hwnd = %win.hwnd_hex, title = %win.title, "dumping UIA tree");
        match uia_dump::dump_uia_tree(win.hwnd, win.title.clone(), args.depth, args.max_nodes) {
            Ok(info) => Some(info),
            Err(err) => {
                warn!(error = %err, "UIA dump failed");
                notes.push(format!("UIA dump failed: {err}"));
                None
            }
        }
    } else {
        notes.push(format!(
            "No window matched filter '{}'. Make sure Gemini desktop app is running and visible, or pass --filter <keyword>.",
            filter
        ));
        None
    };

    Ok(ProbeReport {
        ts: now_unix_ts(),
        filter_used: filter,
        matched_processes,
        matched_windows,
        framework: framework_info,
        cdp: cdp_info,
        uia: uia_info,
        notes,
    })
}

async fn probe_cdp(processes: &[crate::protocol::ProcessInfo]) -> CdpProbeInfo {
    let mut cmdline_ports = BTreeSet::new();
    let mut candidate_ports = BTreeSet::new();

    for p in processes {
        if let Some(cmd) = &p.command_line {
            if let Some(port) = extract_debug_port(cmd) {
                cmdline_ports.insert(port);
                candidate_ports.insert(port);
            }
        }
        for &port in &p.listening_local_ports {
            candidate_ports.insert(port);
        }
    }

    let mut endpoints = Vec::new();
    let mut notes = Vec::new();

    for &port in &candidate_ports {
        debug!(port, "probing local TCP port for CDP /json/version");
        if let Some(ep) = probe_single_cdp_port(port).await {
            endpoints.push(ep);
        }
    }

    if endpoints.is_empty() {
        if candidate_ports.is_empty() {
            notes.push(
                "No --remote-debugging-port flag or local listening TCP ports found on matched processes."
                    .to_string(),
            );
        } else {
            notes.push(format!(
                "Probed {} listening local port(s), none responded as a valid CDP endpoint.",
                candidate_ports.len()
            ));
        }
    }

    CdpProbeInfo {
        available: !endpoints.is_empty(),
        commandline_debug_ports: cmdline_ports.into_iter().collect(),
        probed_ports: candidate_ports.into_iter().collect(),
        endpoints,
        notes,
    }
}

fn extract_debug_port(cmdline: &str) -> Option<u16> {
    let lower = cmdline.to_lowercase();
    let key = "--remote-debugging-port=";
    if let Some(idx) = lower.find(key) {
        let rest = &cmdline[idx + key.len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        return digits.parse::<u16>().ok();
    }
    None
}

async fn probe_single_cdp_port(port: u16) -> Option<CdpEndpoint> {
    let version_body = http_get_localhost(port, "/json/version").await?;
    let version_val: Value = serde_json::from_str(&version_body).ok()?;

    let browser = version_val
        .get("Browser")
        .and_then(|v| v.as_str())
        .map(String::from);
    let protocol_version = version_val
        .get("Protocol-Version")
        .and_then(|v| v.as_str())
        .map(String::from);
    let websocket_debugger_url = version_val
        .get("webSocketDebuggerUrl")
        .and_then(|v| v.as_str())
        .map(String::from);

    if browser.is_none() && websocket_debugger_url.is_none() {
        return None;
    }

    let mut sample_targets = Vec::new();
    let mut targets_count = 0usize;
    if let Some(list_body) = http_get_localhost(port, "/json/list").await {
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&list_body) {
            targets_count = arr.len();
            for item in arr.iter().take(5) {
                sample_targets.push(CdpTargetSummary {
                    target_type: item.get("type").and_then(|v| v.as_str()).map(String::from),
                    title: item.get("title").and_then(|v| v.as_str()).map(String::from),
                    url: item.get("url").and_then(|v| v.as_str()).map(String::from),
                });
            }
        }
    }

    Some(CdpEndpoint {
        port,
        browser,
        protocol_version,
        websocket_debugger_url,
        targets_count,
        sample_targets,
    })
}

async fn http_get_localhost(port: u16, path: &str) -> Option<String> {
    let addr = format!("127.0.0.1:{port}");
    let mut stream = tokio::time::timeout(Duration::from_millis(600), TcpStream::connect(&addr))
        .await
        .ok()?
        .ok()?;

    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    tokio::time::timeout(Duration::from_millis(600), stream.write_all(req.as_bytes()))
        .await
        .ok()?
        .ok()?;

    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_millis(800), stream.read_to_end(&mut buf)).await;
    if buf.is_empty() {
        return None;
    }

    let text = String::from_utf8_lossy(&buf);
    let (headers, body) = text.split_once("\r\n\r\n")?;
    if !headers.starts_with("HTTP/1.1 200") && !headers.starts_with("HTTP/1.0 200") {
        return None;
    }
    Some(body.trim().to_string())
}

/// Render a concise, human-readable text summary of `ProbeReport` to stdout.
pub fn print_human_report(report: &ProbeReport) {
    println!("=== Gemini Desktop Probe (filter: {}) ===", report.filter_used);
    println!(
        "Framework: {} (confidence: {})",
        report.framework.detected, report.framework.confidence
    );
    for ev in &report.framework.evidence {
        println!("  - {ev}");
    }

    println!("\nMatched Processes ({}):", report.matched_processes.len());
    for p in &report.matched_processes {
        println!(
            "  PID={} PPID={} Name={} Ports={:?}",
            p.pid, p.ppid, p.name, p.listening_local_ports
        );
        if let Some(exe) = &p.exe_path {
            println!("    exe: {exe}");
        }
        if !p.loaded_hint_modules.is_empty() {
            println!("    modules: {:?}", p.loaded_hint_modules);
        }
        if let Some(cmd) = &p.command_line {
            let preview: String = cmd.chars().take(180).collect();
            println!("    cmd: {preview}");
        }
    }

    println!("\nMatched Windows ({}):", report.matched_windows.len());
    for w in &report.matched_windows {
        println!(
            "  HWND={} PID={} Visible={} Class='{}' Title='{}' Rect=({},{},{},{})",
            w.hwnd_hex,
            w.pid,
            w.is_visible,
            w.class_name,
            w.title,
            w.rect.left,
            w.rect.top,
            w.rect.right,
            w.rect.bottom
        );
    }

    println!("\nCDP Availability: {}", report.cdp.available);
    println!("  cmdline_debug_ports: {:?}", report.cdp.commandline_debug_ports);
    println!("  probed_ports: {:?}", report.cdp.probed_ports);
    for ep in &report.cdp.endpoints {
        println!(
            "  [CDP :{}] browser={:?} proto={:?} targets={} ws={:?}",
            ep.port, ep.browser, ep.protocol_version, ep.targets_count, ep.websocket_debugger_url
        );
        for t in &ep.sample_targets {
            println!("    target: type={:?} title={:?} url={:?}", t.target_type, t.title, t.url);
        }
    }
    for n in &report.cdp.notes {
        println!("  note: {n}");
    }

    if let Some(uia) = &report.uia {
        println!(
            "\nUIA Dump: target={} ('{}') depth={} visited={} truncated={}",
            uia.target_hwnd_hex,
            uia.target_title,
            uia.max_depth,
            uia.total_nodes_visited,
            uia.truncated
        );
        println!("  Candidate Controls ({}):", uia.candidates.len());
        for c in &uia.candidates {
            println!(
                "    [{}] depth={} type={} name='{}' id='{}' class='{}' enabled={}",
                c.role_hint,
                c.depth,
                c.control_type,
                c.name,
                c.automation_id,
                c.class_name,
                c.is_enabled
            );
        }
        if let Some(root) = &uia.tree {
            println!("\n  UIA Tree:");
            print_uia_node(root);
        }
    }

    if !report.notes.is_empty() {
        println!("\nNotes:");
        for n in &report.notes {
            println!("  - {n}");
        }
    }
}

fn print_uia_node(node: &UiaNode) {
    let indent = "  ".repeat(node.depth + 2);
    let mut extras = Vec::new();
    if !node.name.is_empty() {
        extras.push(format!("name='{}'", node.name));
    }
    if !node.automation_id.is_empty() {
        extras.push(format!("id='{}'", node.automation_id));
    }
    if !node.class_name.is_empty() {
        extras.push(format!("class='{}'", node.class_name));
    }
    if node.is_offscreen {
        extras.push("offscreen".to_string());
    }
    println!("{indent}{} {}", node.control_type, extras.join(" "));
    for child in &node.children {
        print_uia_node(child);
    }
}
