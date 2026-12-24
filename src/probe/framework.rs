use crate::protocol::{FrameworkInfo, ProcessInfo, WindowInfo};
use std::path::Path;

/// Infer the desktop framework (Electron / WebView2 / PWA / Native) from process, module,
/// filesystem, and window class evidence.
pub fn detect_framework(processes: &[ProcessInfo], windows: &[WindowInfo]) -> FrameworkInfo {
    let mut evidence = Vec::new();
    let mut electron_score = 0u32;
    let mut webview2_score = 0u32;
    let mut pwa_score = 0u32;
    let mut native_score = 0u32;

    for proc in processes {
        let name_lower = proc.name.to_lowercase();

        if name_lower == "msedgewebview2.exe" {
            webview2_score += 4;
            evidence.push(format!("process {} (pid {})", proc.name, proc.pid));
        }
        if name_lower == "chrome.exe" || name_lower == "msedge.exe" {
            if let Some(cmd) = &proc.command_line {
                let cmd_lower = cmd.to_lowercase();
                if cmd_lower.contains("--app=") || cmd_lower.contains("--app-id=") {
                    pwa_score += 5;
                    evidence.push(format!(
                        "process {} launched with --app / --app-id flag",
                        proc.name
                    ));
                }
            }
        }

        for m in &proc.loaded_hint_modules {
            let ml = m.to_lowercase();
            match ml.as_str() {
                "webview2loader.dll" | "embeddedbrowserwebview.dll" => {
                    webview2_score += 3;
                    evidence.push(format!("pid {} loaded module {}", proc.pid, m));
                }
                "chrome_elf.dll" | "ffmpeg.dll" => {
                    electron_score += 1;
                    evidence.push(format!("pid {} loaded Chromium module {}", proc.pid, m));
                }
                "microsoft.ui.xaml.dll" | "windows.ui.xaml.dll" => {
                    native_score += 2;
                    evidence.push(format!("pid {} loaded WinUI/XAML module {}", proc.pid, m));
                }
                "flutter_windows.dll" | "qt6core.dll" | "qt5core.dll" => {
                    native_score += 3;
                    evidence.push(format!("pid {} loaded native UI module {}", proc.pid, m));
                }
                _ => {}
            }
        }

        if let Some(exe) = &proc.exe_path {
            let exe_path = Path::new(exe);
            if let Some(dir) = exe_path.parent() {
                if dir.join("resources").join("app.asar").exists()
                    || dir.join("resources").join("electron.asar").exists()
                {
                    electron_score += 5;
                    evidence.push(format!(
                        "found Electron resources/app.asar under {}",
                        dir.display()
                    ));
                }
                if dir.join("WebView2Loader.dll").exists() {
                    webview2_score += 3;
                    evidence.push(format!(
                        "found WebView2Loader.dll alongside {}",
                        exe_path.display()
                    ));
                }
            }
        }
    }

    for win in windows {
        let cls = win.class_name.as_str();
        if cls == "Chrome_WidgetWin_1" || cls == "Chrome_WidgetWin_0" {
            electron_score += 2;
            pwa_score += 1;
            evidence.push(format!(
                "window {} ('{}') has Chromium class {}",
                win.hwnd_hex, win.title, cls
            ));
        } else if cls.contains("WebView") || cls == "ApplicationFrameWindow" {
            webview2_score += 1;
            native_score += 1;
            evidence.push(format!(
                "window {} ('{}') has class {}",
                win.hwnd_hex, win.title, cls
            ));
        }
    }

    let (detected, confidence) = if pwa_score >= electron_score
        && pwa_score >= webview2_score
        && pwa_score >= native_score
        && pwa_score > 0
    {
        ("PWA (Chrome/Edge App)", if pwa_score >= 5 { "high" } else { "medium" })
    } else if electron_score >= webview2_score
        && electron_score >= native_score
        && electron_score > 0
    {
        ("Electron / Chromium", if electron_score >= 5 { "high" } else { "medium" })
    } else if webview2_score >= native_score && webview2_score > 0 {
        (
            if native_score > 0 {
                "Native + WebView2 (WinUI/Tauri/Hybrid)"
            } else {
                "WebView2"
            },
            if webview2_score >= 4 { "high" } else { "medium" },
        )
    } else if native_score > 0 {
        ("Native (WinUI/XAML/Qt/Flutter)", "medium")
    } else {
        ("Unknown", "low")
    };

    FrameworkInfo {
        detected: detected.to_string(),
        confidence: confidence.to_string(),
        evidence,
    }
}
