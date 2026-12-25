pub const DEFAULT_MUTEX_NAME: &str = "Local\\com.smallcat.gemini-bridge.harness.single-instance";
pub const DEFAULT_ACTIVATE_EVENT_NAME: &str =
    "Local\\com.smallcat.gemini-bridge.harness.activate";

pub enum AcquireOutcome {
    Primary(SingleInstanceGuard),
    #[allow(dead_code)]
    AlreadyRunning { signaled: bool },
}

#[cfg(windows)]
mod win {
    use super::AcquireOutcome;
    use std::ffi::c_void;
    use std::thread::JoinHandle;

    const ERROR_ALREADY_EXISTS: u32 = 183;
    const EVENT_MODIFY_STATE: u32 = 0x0002;
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const ASFW_ANY: u32 = 0xFFFF_FFFF;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(
            attributes: *const c_void,
            initial_owner: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn CreateEventW(
            attributes: *const c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn OpenEventW(desired_access: u32, inherit_handle: i32, name: *const u16) -> *mut c_void;
        fn SetEvent(handle: *mut c_void) -> i32;
        fn WaitForMultipleObjects(
            count: u32,
            handles: *const *mut c_void,
            wait_all: i32,
            milliseconds: u32,
        ) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn AllowSetForegroundWindow(process_id: u32) -> i32;
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct SingleInstanceGuard {
        mutex_handle: usize,
        activate_event: usize,
        shutdown_event: usize,
        listener: Option<JoinHandle<()>>,
    }

    impl SingleInstanceGuard {
        pub fn acquire(mutex_name: &str, activate_event_name: &str) -> Result<AcquireOutcome, String> {
            let mutex_w = to_wide_null(mutex_name);
            let event_w = to_wide_null(activate_event_name);

            let mutex_handle = unsafe { CreateMutexW(std::ptr::null(), 0, mutex_w.as_ptr()) };
            if mutex_handle.is_null() {
                return Err(format!(
                    "创建单实例互斥锁失败: {}",
                    std::io::Error::last_os_error()
                ));
            }

            let last_err = unsafe { GetLastError() };
            if last_err == ERROR_ALREADY_EXISTS {
                unsafe {
                    CloseHandle(mutex_handle);
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                }
                let signaled = unsafe {
                    let ev = OpenEventW(EVENT_MODIFY_STATE, 0, event_w.as_ptr());
                    if ev.is_null() {
                        false
                    } else {
                        let ok = SetEvent(ev) != 0;
                        CloseHandle(ev);
                        ok
                    }
                };
                return Ok(AcquireOutcome::AlreadyRunning { signaled });
            }

            let activate_event =
                unsafe { CreateEventW(std::ptr::null(), 0, 0, event_w.as_ptr()) };
            if activate_event.is_null() {
                unsafe { CloseHandle(mutex_handle) };
                return Err(format!(
                    "创建唤醒事件失败: {}",
                    std::io::Error::last_os_error()
                ));
            }

            let shutdown_event =
                unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if shutdown_event.is_null() {
                unsafe {
                    CloseHandle(activate_event);
                    CloseHandle(mutex_handle);
                }
                return Err(format!(
                    "创建退出事件失败: {}",
                    std::io::Error::last_os_error()
                ));
            }

            Ok(AcquireOutcome::Primary(Self {
                mutex_handle: mutex_handle as usize,
                activate_event: activate_event as usize,
                shutdown_event: shutdown_event as usize,
                listener: None,
            }))
        }

        pub fn spawn_activation_listener<F>(&mut self, on_activate: F)
        where
            F: Fn() + Send + 'static,
        {
            if self.listener.is_some() {
                return;
            }
            let activate = self.activate_event;
            let shutdown = self.shutdown_event;
            let handle = std::thread::spawn(move || {
                let handles = [activate as *mut c_void, shutdown as *mut c_void];
                loop {
                    let wait = unsafe {
                        WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE)
                    };
                    if wait == WAIT_OBJECT_0 {
                        on_activate();
                    } else {
                        break;
                    }
                }
            });
            self.listener = Some(handle);
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = SetEvent(self.shutdown_event as *mut c_void);
            }
            if let Some(handle) = self.listener.take() {
                let _ = handle.join();
            }
            unsafe {
                CloseHandle(self.shutdown_event as *mut c_void);
                CloseHandle(self.activate_event as *mut c_void);
                CloseHandle(self.mutex_handle as *mut c_void);
            }
        }
    }
}

#[cfg(not(windows))]
mod win {
    use super::AcquireOutcome;

    pub struct SingleInstanceGuard;

    impl SingleInstanceGuard {
        pub fn acquire(
            _mutex_name: &str,
            _activate_event_name: &str,
        ) -> Result<AcquireOutcome, String> {
            Ok(AcquireOutcome::Primary(Self))
        }

        pub fn spawn_activation_listener<F>(&mut self, _on_activate: F)
        where
            F: Fn() + Send + 'static,
        {
        }
    }
}

pub use win::SingleInstanceGuard;

pub fn acquire_default() -> Result<AcquireOutcome, String> {
    SingleInstanceGuard::acquire(DEFAULT_MUTEX_NAME, DEFAULT_ACTIVATE_EVENT_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn enforces_single_instance_and_signals_primary_wakeup() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mutex_name = format!("Local\\gb_harness_test_mutex_{nonce}");
        let event_name = format!("Local\\gb_harness_test_event_{nonce}");

        let primary = match SingleInstanceGuard::acquire(&mutex_name, &event_name).unwrap() {
            AcquireOutcome::Primary(g) => g,
            AcquireOutcome::AlreadyRunning { .. } => panic!("expected primary instance"),
        };

        let wakeups = Arc::new(AtomicUsize::new(0));
        let wakeups_clone = Arc::clone(&wakeups);
        let mut primary = primary;
        primary.spawn_activation_listener(move || {
            wakeups_clone.fetch_add(1, Ordering::SeqCst);
        });

        // Second instance must be rejected and signal the primary instance.
        match SingleInstanceGuard::acquire(&mutex_name, &event_name).unwrap() {
            AcquireOutcome::AlreadyRunning { signaled } => {
                #[cfg(windows)]
                assert!(signaled, "secondary instance should signal wakeup event");
                #[cfg(not(windows))]
                let _ = signaled;
            }
            AcquireOutcome::Primary(_) => panic!("expected secondary instance to detect running primary"),
        }

        #[cfg(windows)]
        {
            for _ in 0..40 {
                if wakeups.load(Ordering::SeqCst) > 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            assert_eq!(wakeups.load(Ordering::SeqCst), 1);
        }

        drop(primary);

        // After primary exits, a new instance can acquire ownership cleanly.
        match SingleInstanceGuard::acquire(&mutex_name, &event_name).unwrap() {
            AcquireOutcome::Primary(_g) => {}
            AcquireOutcome::AlreadyRunning { .. } => {
                panic!("expected clean acquisition after primary drop")
            }
        }
    }
}
