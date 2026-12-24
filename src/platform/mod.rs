//! Platform-specific Windows utilities:
//! - Global Named Mutex (thread-affinity-safe across Tokio async tasks)
//! - Clipboard backup/restore RAII guard
//! - Window activation & SendInput keystrokes

use crate::error::BridgeError;
use anyhow::{anyhow, Result};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use tracing::{debug, warn};

use windows::core::w;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HGLOBAL, HWND, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_A,
    VK_BACK, VK_CONTROL, VK_RETURN, VK_V,
};
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE,
};

const CF_UNICODETEXT: u32 = 13;

/// Cross-process Windows Named Mutex guard (`Local\gemini-bridge-desktop-lock`).
/// Uses a dedicated OS owner thread so `WaitForSingleObject` and `ReleaseMutex` always run on
/// the same thread even when held across Tokio `.await` suspension points.
pub struct GlobalMutexGuard {
    release_tx: Option<mpsc::Sender<()>>,
    join_handle: Option<thread::JoinHandle<()>>,
}

impl GlobalMutexGuard {
    /// Acquire the named mutex, invoking `on_queued` if another instance currently holds it.
    pub fn acquire<F>(timeout: Duration, mut on_queued: F) -> Result<Self, BridgeError>
    where
        F: FnMut(),
    {
        let (status_tx, status_rx) = mpsc::channel::<Result<bool, BridgeError>>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let timeout_ms = timeout.as_millis().min(u32::MAX as u128) as u32;

        let join_handle = thread::spawn(move || unsafe {
            let handle = match CreateMutexW(None, false, w!("Local\\gemini-bridge-desktop-lock")) {
                Ok(h) => h,
                Err(e) => {
                    let _ = status_tx.send(Err(BridgeError::Other(anyhow!(
                        "CreateMutexW failed: {e}"
                    ))));
                    return;
                }
            };

            // Fast non-blocking check to detect contention and notify caller (`queued`).
            let first = WaitForSingleObject(handle, 0);
            let acquired = if first == WAIT_OBJECT_0 || first == WAIT_ABANDONED {
                if first == WAIT_ABANDONED {
                    warn!("acquired abandoned global mutex from a previously crashed instance");
                }
                let _ = status_tx.send(Ok(false));
                true
            } else if first == WAIT_TIMEOUT {
                // Signal caller that we are queued, then wait up to timeout_ms.
                let _ = status_tx.send(Ok(true));
                let wait = WaitForSingleObject(handle, timeout_ms);
                if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
                    if wait == WAIT_ABANDONED {
                        warn!("acquired abandoned global mutex after queue wait");
                    }
                    let _ = status_tx.send(Ok(false));
                    true
                } else if wait == WAIT_TIMEOUT {
                    let _ = status_tx.send(Err(BridgeError::Timeout(
                        "Timed out waiting in queue for another gemini-bridge instance".to_string(),
                    )));
                    false
                } else {
                    let _ = status_tx.send(Err(BridgeError::Other(anyhow!(
                        "WaitForSingleObject returned unexpected status: {:?}",
                        wait
                    ))));
                    false
                }
            } else {
                let _ = status_tx.send(Err(BridgeError::Other(anyhow!(
                    "WaitForSingleObject(0) failed: {:?}",
                    first
                ))));
                false
            };

            if acquired {
                // Hold the mutex until the guard is dropped.
                let _ = release_rx.recv();
                let _ = ReleaseMutex(handle);
                debug!("released global desktop mutex");
            }
            let _ = CloseHandle(handle);
        });

        match status_rx.recv() {
            Ok(Ok(false)) => {
                // Acquired immediately.
                Ok(Self {
                    release_tx: Some(release_tx),
                    join_handle: Some(join_handle),
                })
            }
            Ok(Ok(true)) => {
                // Contended — emit queued status and wait for second signal.
                on_queued();
                match status_rx.recv() {
                    Ok(Ok(_)) => Ok(Self {
                        release_tx: Some(release_tx),
                        join_handle: Some(join_handle),
                    }),
                    Ok(Err(e)) => {
                        let _ = join_handle.join();
                        Err(e)
                    }
                    Err(_) => {
                        let _ = join_handle.join();
                        Err(BridgeError::Other(anyhow!(
                            "Mutex owner thread exited unexpectedly while queued"
                        )))
                    }
                }
            }
            Ok(Err(e)) => {
                let _ = join_handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = join_handle.join();
                Err(BridgeError::Other(anyhow!(
                    "Mutex owner thread exited unexpectedly"
                )))
            }
        }
    }
}

impl Drop for GlobalMutexGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.release_tx.take() {
            let _ = tx.send(());
        }
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.join();
        }
    }
}

/// RAII guard that snapshots the user's current clipboard UTF-16 text and restores it on drop.
/// If the clipboard had no text beforehand, clears it on drop so prompts/replies are not leaked.
pub struct ClipboardGuard {
    original: Option<String>,
}

impl ClipboardGuard {
    pub fn backup() -> Self {
        let original = clipboard_get_text().unwrap_or(None);
        Self { original }
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        match &self.original {
            Some(text) => {
                if let Err(err) = clipboard_set_text(text) {
                    warn!(error = %err, "failed to restore original clipboard text");
                }
            }
            None => {
                if let Err(err) = clipboard_clear() {
                    warn!(error = %err, "failed to clear clipboard on restore");
                }
            }
        }
    }
}

fn open_clipboard_with_retry() -> Result<()> {
    for _ in 0..12 {
        unsafe {
            if OpenClipboard(HWND::default()).is_ok() {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err(anyhow!("OpenClipboard failed after retries"))
}

pub fn clipboard_clear() -> Result<()> {
    open_clipboard_with_retry()?;
    let res = unsafe {
        EmptyClipboard().map_err(|e| anyhow!("EmptyClipboard failed: {e}"))
    };
    unsafe {
        let _ = CloseClipboard();
    }
    res
}

pub fn clipboard_get_text() -> Result<Option<String>> {
    open_clipboard_with_retry()?;
    let result = unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            Ok(None)
        } else {
            match GetClipboardData(CF_UNICODETEXT) {
                Ok(handle) => {
                    let hglobal = HGLOBAL(handle.0);
                    let ptr = GlobalLock(hglobal) as *const u16;
                    if ptr.is_null() {
                        Ok(None)
                    } else {
                        let mut len = 0usize;
                        while *ptr.add(len) != 0 {
                            len += 1;
                        }
                        let slice = std::slice::from_raw_parts(ptr, len);
                        let text = String::from_utf16_lossy(slice);
                        let _ = GlobalUnlock(hglobal);
                        Ok(Some(text))
                    }
                }
                Err(_) => Ok(None),
            }
        }
    };
    unsafe {
        let _ = CloseClipboard();
    }
    result
}

pub fn clipboard_set_text(text: &str) -> Result<()> {
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let byte_len = utf16.len() * size_of::<u16>();

    open_clipboard_with_retry()?;
    let res = unsafe {
        if let Err(e) = EmptyClipboard() {
            let _ = CloseClipboard();
            return Err(anyhow!("EmptyClipboard failed: {e}"));
        }

        let hmem = match GlobalAlloc(GMEM_MOVEABLE, byte_len) {
            Ok(h) => h,
            Err(e) => {
                let _ = CloseClipboard();
                return Err(anyhow!("GlobalAlloc failed: {e}"));
            }
        };

        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            let _ = CloseClipboard();
            return Err(anyhow!("GlobalLock returned null"));
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
        let _ = GlobalUnlock(hmem);

        match SetClipboardData(CF_UNICODETEXT, HANDLE(hmem.0)) {
            Ok(_) => Ok(()),
            Err(e) => Err(anyhow!("SetClipboardData failed: {e}")),
        }
    };

    unsafe {
        let _ = CloseClipboard();
    }
    res
}

/// Bring the target window to the foreground (restoring if minimized).
pub fn activate_window(hwnd: isize) {
    unsafe {
        let h = HWND(hwnd as *mut c_void);
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
        let _ = SetForegroundWindow(h);
    }
}

fn key_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if key_up {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send_inputs(inputs: &[INPUT]) -> Result<()> {
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        return Err(anyhow!(
            "SendInput sent {} of {} events",
            sent,
            inputs.len()
        ));
    }
    Ok(())
}

pub fn send_ctrl_v() -> Result<()> {
    let seq = [
        key_input(VK_CONTROL, false),
        key_input(VK_V, false),
        key_input(VK_V, true),
        key_input(VK_CONTROL, true),
    ];
    send_inputs(&seq)
}

pub fn send_ctrl_a_backspace() -> Result<()> {
    let seq = [
        key_input(VK_CONTROL, false),
        key_input(VK_A, false),
        key_input(VK_A, true),
        key_input(VK_CONTROL, true),
        key_input(VK_BACK, false),
        key_input(VK_BACK, true),
    ];
    send_inputs(&seq)
}

pub fn send_enter() -> Result<()> {
    let seq = [key_input(VK_RETURN, false), key_input(VK_RETURN, true)];
    send_inputs(&seq)
}
