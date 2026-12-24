use crate::protocol::{ProcessInfo, RectInfo, WindowInfo};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::net::Ipv4Addr;
use std::process::Command;
use tracing::debug;

use windows::core::PWSTR;
use windows::Win32::Foundation::{BOOL, CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::Networking::WinSock::AF_INET;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, Process32FirstW, Process32NextW,
    MODULEENTRY32W, PROCESSENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible,
};

#[derive(Debug, Clone)]
pub struct RawProcess {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub exe_path: Option<String>,
}

const HINT_MODULES: &[&str] = &[
    "webview2loader.dll",
    "embeddedbrowserwebview.dll",
    "msedgewebview2.exe",
    "chrome_elf.dll",
    "libcef.dll",
    "electron.exe",
    "ffmpeg.dll",
    "d3dcompiler_47.dll",
    "microsoft.ui.xaml.dll",
    "windows.ui.xaml.dll",
    "flutter_windows.dll",
    "qt6core.dll",
    "qt5core.dll",
];

/// Enumerate all processes on the machine via ToolHelp snapshot.
pub fn enumerate_all_processes() -> Result<Vec<RawProcess>> {
    let mut results = Vec::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .context("CreateToolhelp32Snapshot(SNAPPROCESS) failed")?;
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let name = utf16_nul_to_string(&entry.szExeFile);
                let pid = entry.th32ProcessID;
                let ppid = entry.th32ParentProcessID;
                let exe_path = query_process_exe_path(pid);
                results.push(RawProcess {
                    pid,
                    ppid,
                    name,
                    exe_path,
                });

                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    Ok(results)
}

fn query_process_exe_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if ok && len > 0 {
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        } else {
            None
        }
    }
}

/// Enumerate all top-level windows.
pub fn enumerate_all_windows(proc_names: &HashMap<u32, String>) -> Vec<WindowInfo> {
    struct EnumState<'a> {
        proc_names: &'a HashMap<u32, String>,
        windows: Vec<WindowInfo>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam.0 as *mut EnumState<'_>);

        let title_len = GetWindowTextLengthW(hwnd);
        let title = if title_len > 0 {
            let mut buf = vec![0u16; (title_len + 1) as usize];
            let copied = GetWindowTextW(hwnd, &mut buf);
            String::from_utf16_lossy(&buf[..copied as usize])
        } else {
            String::new()
        };

        let mut class_buf = [0u16; 256];
        let class_len = GetClassNameW(hwnd, &mut class_buf);
        let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let is_visible = IsWindowVisible(hwnd).as_bool();

        let mut rect = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rect);

        let hwnd_val = hwnd.0 as isize;
        state.windows.push(WindowInfo {
            hwnd: hwnd_val,
            hwnd_hex: format!("0x{:X}", hwnd_val as usize),
            pid,
            process_name: state.proc_names.get(&pid).cloned(),
            title,
            class_name,
            is_visible,
            rect: RectInfo {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            },
        });

        BOOL(1)
    }

    let mut state = EnumState {
        proc_names,
        windows: Vec::new(),
    };

    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut _ as isize));
    }

    state.windows
}

/// Find Gemini desktop windows and their process tree.
/// When `keyword` is the default `"gemini"`, match official Gemini Desktop executables
/// (`Gemini.exe`, `GeminiAppLauncher.exe`, `GeminiConnector.exe`, etc.) to avoid false positives
/// from IDE windows or tools whose title/path merely contains "gemini-bridge".
pub fn collect_target_processes_and_windows(
    keyword: &str,
) -> Result<(Vec<ProcessInfo>, Vec<WindowInfo>)> {
    let kw = keyword.to_lowercase();
    let strict_gemini = kw == "gemini";
    let self_pid = std::process::id();

    let all_procs = enumerate_all_processes()?;
    let proc_map: HashMap<u32, RawProcess> =
        all_procs.iter().cloned().map(|p| (p.pid, p)).collect();
    let proc_names: HashMap<u32, String> =
        all_procs.iter().map(|p| (p.pid, p.name.clone())).collect();

    let all_windows = enumerate_all_windows(&proc_names);

    // 1. Identify seed PIDs.
    let mut seed_pids: HashSet<u32> = HashSet::new();
    let mut matched_windows: Vec<WindowInfo> = Vec::new();

    for p in &all_procs {
        if p.pid == self_pid {
            continue;
        }
        let name_lower = p.name.to_lowercase();
        let path_lower = p.exe_path.as_deref().unwrap_or("").to_lowercase();

        let matched = if strict_gemini {
            name_lower == "gemini.exe"
                || name_lower == "geminiapplauncher.exe"
                || name_lower == "geminiconnector.exe"
                || name_lower == "geminicrashpadhandler.exe"
                || path_lower.contains("\\google\\gemini\\")
        } else {
            (name_lower.contains(&kw) || path_lower.contains(&kw))
                && name_lower != "gemini-bridge.exe"
        };

        if matched {
            seed_pids.insert(p.pid);
        }
    }

    // 2. Expand seed PIDs to include descendants (e.g. Electron renderer/gpu/utility/connector).
    let mut expanded_pids = seed_pids.clone();
    loop {
        let before = expanded_pids.len();
        for p in &all_procs {
            if expanded_pids.contains(&p.ppid) && p.pid != self_pid {
                expanded_pids.insert(p.pid);
            }
        }
        if expanded_pids.len() == before {
            break;
        }
    }

    for w in &all_windows {
        if w.pid == self_pid {
            continue;
        }
        let proc_hit = expanded_pids.contains(&w.pid);
        let title_hit =
            !strict_gemini && !w.title.is_empty() && w.title.to_lowercase().contains(&kw);
        if proc_hit || title_hit {
            if title_hit {
                expanded_pids.insert(w.pid);
            }
            if w.is_visible || !w.title.is_empty() {
                matched_windows.push(w.clone());
            }
        }
    }

    // 3. Collect listening local TCP ports and command lines for expanded PIDs.
    let pid_list: Vec<u32> = expanded_pids.iter().copied().collect();
    let listening_ports = get_listening_local_tcp_ports(&expanded_pids);
    let command_lines = query_command_lines_via_cim(&pid_list);

    let mut matched_processes = Vec::new();
    for pid in pid_list {
        if let Some(raw) = proc_map.get(&pid) {
            let loaded_hint_modules = scan_hint_modules(pid);
            let ports = listening_ports.get(&pid).cloned().unwrap_or_default();
            let command_line = command_lines.get(&pid).cloned();
            matched_processes.push(ProcessInfo {
                pid: raw.pid,
                ppid: raw.ppid,
                name: raw.name.clone(),
                exe_path: raw.exe_path.clone(),
                command_line,
                loaded_hint_modules,
                listening_local_ports: ports,
            });
        }
    }
    matched_processes.sort_by_key(|p| p.pid);

    // Sort windows: visible first, larger area first
    matched_windows.sort_by(|a, b| {
        b.is_visible.cmp(&a.is_visible).then_with(|| {
            let area_a = (a.rect.right - a.rect.left).max(0) as i64
                * (a.rect.bottom - a.rect.top).max(0) as i64;
            let area_b = (b.rect.right - b.rect.left).max(0) as i64
                * (b.rect.bottom - b.rect.top).max(0) as i64;
            area_b.cmp(&area_a)
        })
    });

    Ok((matched_processes, matched_windows))
}

fn scan_hint_modules(pid: u32) -> Vec<String> {
    let mut found = Vec::new();
    unsafe {
        let Ok(snapshot) =
            CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid)
        else {
            return found;
        };
        let mut entry = MODULEENTRY32W {
            dwSize: size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };
        if Module32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let mod_name = utf16_nul_to_string(&entry.szModule);
                let lower = mod_name.to_lowercase();
                if HINT_MODULES.iter().any(|h| *h == lower) && !found.contains(&mod_name) {
                    found.push(mod_name);
                }
                if Module32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    found.sort();
    found
}

fn get_listening_local_tcp_ports(target_pids: &HashSet<u32>) -> HashMap<u32, Vec<u16>> {
    let mut result: HashMap<u32, Vec<u16>> = HashMap::new();
    if target_pids.is_empty() {
        return result;
    }

    unsafe {
        let mut size: u32 = 0;
        let _ = GetExtendedTcpTable(
            None,
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
        if size == 0 {
            return result;
        }
        let mut buf = vec![0u8; size as usize];
        let ret = GetExtendedTcpTable(
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
        if ret != 0 {
            debug!("GetExtendedTcpTable returned error code {}", ret);
            return result;
        }

        let table = &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
        let count = table.dwNumEntries as usize;
        let rows_ptr = table.table.as_ptr();
        let rows = std::slice::from_raw_parts(rows_ptr, count);

        for row in rows {
            if !target_pids.contains(&row.dwOwningPid) {
                continue;
            }
            let addr = Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes());
            if addr.is_loopback() || addr.is_unspecified() {
                let port = u16::from_be((row.dwLocalPort & 0xFFFF) as u16);
                let entry = result.entry(row.dwOwningPid).or_default();
                if !entry.contains(&port) {
                    entry.push(port);
                }
            }
        }
    }

    for ports in result.values_mut() {
        ports.sort();
    }
    result
}

#[derive(Debug, Deserialize)]
struct CimProcessCmd {
    #[serde(rename = "ProcessId")]
    process_id: u32,
    #[serde(rename = "CommandLine")]
    command_line: Option<String>,
}

fn query_command_lines_via_cim(pids: &[u32]) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    if pids.is_empty() {
        return map;
    }

    let filter = pids
        .iter()
        .map(|p| format!("ProcessId={p}"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let script = format!(
        "Get-CimInstance Win32_Process -Filter \"{filter}\" | Select-Object ProcessId,CommandLine | ConvertTo-Json -Compress"
    );

    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output();

    let Ok(output) = output else {
        return map;
    };
    if !output.status.success() {
        return map;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return map;
    }

    if let Ok(items) = serde_json::from_str::<Vec<CimProcessCmd>>(trimmed) {
        for item in items {
            if let Some(cmd) = item.command_line {
                map.insert(item.process_id, cmd);
            }
        }
    } else if let Ok(item) = serde_json::from_str::<CimProcessCmd>(trimmed) {
        if let Some(cmd) = item.command_line {
            map.insert(item.process_id, cmd);
        }
    }

    map
}

fn utf16_nul_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Inspect the OS TCP listener table to identify which local process owns `127.0.0.1:<port>`.
/// Returns `(pid, process_name, full_exe_path)` when resolved.
pub fn find_local_port_owner(target_port: u16) -> Option<(u32, String, Option<String>)> {
    let owning_pid = unsafe {
        let mut size: u32 = 0;
        let _ = GetExtendedTcpTable(
            None,
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let ret = GetExtendedTcpTable(
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
        if ret != 0 {
            return None;
        }

        let table = &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
        let count = table.dwNumEntries as usize;
        let rows = std::slice::from_raw_parts(table.table.as_ptr(), count);

        let mut found_pid = None;
        for row in rows {
            let addr = Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes());
            if addr.is_loopback() || addr.is_unspecified() {
                let port = u16::from_be((row.dwLocalPort & 0xFFFF) as u16);
                if port == target_port && row.dwOwningPid != 0 {
                    found_pid = Some(row.dwOwningPid);
                    break;
                }
            }
        }
        found_pid
    }?;

    let exe_path = query_process_exe_path(owning_pid);
    let proc_name = exe_path
        .as_deref()
        .and_then(|p| std::path::Path::new(p).file_name())
        .and_then(|s| s.to_str())
        .map(String::from)
        .or_else(|| {
            enumerate_all_processes()
                .ok()?
                .into_iter()
                .find(|p| p.pid == owning_pid)
                .map(|p| p.name)
        })
        .unwrap_or_else(|| format!("pid:{owning_pid}"));

    Some((owning_pid, proc_name, exe_path))
}

