use serde::Serialize;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_unix_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    Init {
        driver: String,
        session: String,
        ts: u64,
    },
    Status {
        state: String,
        ts: u64,
    },
    Delta {
        text: String,
        ts: u64,
    },
    Exec {
        step: usize,
        command: String,
        exit_code: i32,
        stdout: String,
        stderr: String,
        duration_ms: u64,
        timed_out: bool,
        ts: u64,
    },
    Blocked {
        reason: String,
        detail: String,
        ts: u64,
    },
    PermissionHandled {
        mode: String,
        decision: String,
        kind: String,
        title: String,
        targets: Vec<String>,
        ts: u64,
    },
    Result {
        content: String,
        duration_ms: u64,
        ts: u64,
    },
    Error {
        code: String,
        message: String,
        ts: u64,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeReport {
    pub ts: u64,
    pub filter_used: String,
    pub matched_processes: Vec<ProcessInfo>,
    pub matched_windows: Vec<WindowInfo>,
    pub framework: FrameworkInfo,
    pub cdp: CdpProbeInfo,
    pub uia: Option<UiaProbeInfo>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub exe_path: Option<String>,
    pub command_line: Option<String>,
    pub loaded_hint_modules: Vec<String>,
    pub listening_local_ports: Vec<u16>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub hwnd_hex: String,
    pub pid: u32,
    pub process_name: Option<String>,
    pub title: String,
    pub class_name: String,
    pub is_visible: bool,
    pub rect: RectInfo,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct RectInfo {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct FrameworkInfo {
    pub detected: String,
    pub confidence: String,
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CdpProbeInfo {
    pub available: bool,
    pub commandline_debug_ports: Vec<u16>,
    pub probed_ports: Vec<u16>,
    pub endpoints: Vec<CdpEndpoint>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CdpEndpoint {
    pub port: u16,
    pub browser: Option<String>,
    pub protocol_version: Option<String>,
    pub websocket_debugger_url: Option<String>,
    pub targets_count: usize,
    pub sample_targets: Vec<CdpTargetSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CdpTargetSummary {
    pub target_type: Option<String>,
    pub title: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UiaProbeInfo {
    pub target_hwnd_hex: String,
    pub target_title: String,
    pub max_depth: usize,
    pub max_nodes: usize,
    pub total_nodes_visited: usize,
    pub truncated: bool,
    pub candidates: Vec<UiaCandidate>,
    pub tree: Option<UiaNode>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UiaNode {
    pub depth: usize,
    pub control_type: String,
    pub name: String,
    pub automation_id: String,
    pub class_name: String,
    pub is_enabled: bool,
    pub is_offscreen: bool,
    pub rect: Option<RectInfo>,
    pub children: Vec<UiaNode>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UiaCandidate {
    pub role_hint: String,
    pub control_type: String,
    pub name: String,
    pub automation_id: String,
    pub class_name: String,
    pub depth: usize,
    pub is_enabled: bool,
    pub rect: Option<RectInfo>,
}
