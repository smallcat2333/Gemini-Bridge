#[cfg(windows)]
mod native {
    use std::ffi::c_void;

    #[repr(C)]
    struct Margins {
        left: i32,
        right: i32,
        top: i32,
        bottom: i32,
    }
    #[repr(C)]
    struct BlurBehind {
        flags: u32,
        enabled: i32,
        region: *mut c_void,
        transition: i32,
    }
    #[repr(C)]
    struct AccentPolicy {
        state: u32,
        flags: u32,
        color: u32,
        animation: u32,
    }
    #[repr(C)]
    struct CompositionData {
        attribute: u32,
        data: *const c_void,
        size: usize,
    }
    type SetComposition = unsafe extern "system" fn(*mut c_void, *const CompositionData) -> i32;

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: *mut c_void,
            attribute: u32,
            value: *const c_void,
            size: u32,
        ) -> i32;
        fn DwmExtendFrameIntoClientArea(hwnd: *mut c_void, margins: *const Margins) -> i32;
        fn DwmEnableBlurBehindWindow(hwnd: *mut c_void, blur: *const BlurBehind) -> i32;
    }
    #[link(name = "gdi32")]
    extern "system" {
        fn CreateRectRgn(left: i32, top: i32, right: i32, bottom: i32) -> *mut c_void;
        fn DeleteObject(object: *mut c_void) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn SetWindowPos(
            hwnd: *mut c_void,
            after: *mut c_void,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            flags: u32,
        ) -> i32;
        fn RedrawWindow(
            hwnd: *mut c_void,
            rect: *const c_void,
            region: *mut c_void,
            flags: u32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }

    pub fn redraw(hwnd: usize) -> Result<(), String> {
        if unsafe { RedrawWindow(hwnd as *mut c_void, std::ptr::null(), std::ptr::null_mut(), 0x481) }
            == 0
        {
            return Err(format!(
                "请求窗口背景重绘失败：{}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    pub fn set_glass(window: &tauri::WebviewWindow, enabled: bool) -> Result<bool, String> {
        let hwnd = window
            .hwnd()
            .map_err(|e| format!("获取窗口句柄失败：{e}"))?
            .0 as *mut c_void;
        let module_name: Vec<u16> = "user32.dll\0".encode_utf16().collect();
        let module = unsafe { GetModuleHandleW(module_name.as_ptr()) };
        let address = if module.is_null() {
            std::ptr::null_mut()
        } else {
            unsafe { GetProcAddress(module, b"SetWindowCompositionAttribute\0".as_ptr()) }
        };
        if address.is_null() {
            return Ok(false);
        }
        let set_composition: SetComposition = unsafe { std::mem::transmute(address) };
        let none = 1i32;
        unsafe {
            DwmSetWindowAttribute(hwnd, 38, &none as *const i32 as *const c_void, 4);
        }
        let edge = if enabled { -1 } else { 0 };
        let margins = Margins {
            left: edge,
            right: edge,
            top: edge,
            bottom: edge,
        };
        let result = unsafe { DwmExtendFrameIntoClientArea(hwnd, &margins) };
        if result < 0 {
            return Err(format!("同步窗口玻璃区域失败：{result:#x}"));
        }
        let region = if enabled {
            unsafe { CreateRectRgn(0, 0, -1, -1) }
        } else {
            std::ptr::null_mut()
        };
        if enabled && region.is_null() {
            return Err("创建透明窗口区域失败".into());
        }
        let blur = BlurBehind {
            flags: if enabled { 3 } else { 1 },
            enabled: i32::from(enabled),
            region,
            transition: 0,
        };
        let result = unsafe { DwmEnableBlurBehindWindow(hwnd, &blur) };
        if !region.is_null() {
            unsafe {
                DeleteObject(region);
            }
        }
        if result < 0 {
            return Err(format!("同步透明窗口区域失败：{result:#x}"));
        }
        unsafe {
            SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, 0, 0, 0x37);
        }
        let policy = AccentPolicy {
            state: if enabled { 4 } else { 0 },
            flags: 0,
            color: 0x801e1917,
            animation: 0,
        };
        let data = CompositionData {
            attribute: 19,
            data: &policy as *const AccentPolicy as *const c_void,
            size: std::mem::size_of::<AccentPolicy>(),
        };
        if unsafe { set_composition(hwnd, &data) } == 0 {
            return Err("切换磨砂玻璃背景失败".into());
        }
        let color: u32 = if enabled { 0xfffffffe } else { 0xffffffff };
        for attribute in [35, 34] {
            unsafe {
                DwmSetWindowAttribute(hwnd, attribute, &color as *const u32 as *const c_void, 4);
            }
        }
        Ok(enabled)
    }
}

pub fn apply(window: &tauri::WebviewWindow, enabled: bool) -> Result<bool, String> {
    #[cfg(windows)]
    {
        window
            .set_theme(Some(tauri::Theme::Dark))
            .map_err(|e| format!("同步窗口背景主题失败：{e}"))?;
        let webview: &tauri::Webview = window.as_ref();
        webview
            .set_background_color(Some(tauri::window::Color(0, 0, 0, 0)))
            .map_err(|e| format!("同步透明网页背景失败：{e}"))?;
        native::set_glass(window, enabled)
    }
    #[cfg(not(windows))]
    {
        let _ = (window, enabled);
        Ok(false)
    }
}

pub fn refresh(window: &tauri::WebviewWindow) -> Result<(), String> {
    #[cfg(windows)]
    {
        let hwnd = window.hwnd().map_err(|e| e.to_string())?.0 as usize;
        window
            .with_webview(move |webview| {
                let controller = webview.controller();
                let result = unsafe {
                    let mut bounds = Default::default();
                    controller
                        .Bounds(&mut bounds)
                        .and_then(|_| controller.SetBounds(bounds))
                        .and_then(|_| controller.NotifyParentWindowPositionChanged())
                };
                if let Err(error) = result {
                    eprintln!("同步 WebView 首显合成失败：{error}");
                }
                if let Err(error) = native::redraw(hwnd) {
                    eprintln!("{error}");
                }
            })
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    let _ = window;
    Ok(())
}

#[tauri::command]
pub fn set_window_glass(window: tauri::WebviewWindow, enabled: bool) -> Result<bool, String> {
    let result = apply(&window, enabled);
    let _ = refresh(&window);
    result
}
