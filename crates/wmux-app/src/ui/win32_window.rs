//! Direct Win32 window control helpers for custom frameless GPUI titlebars.
//!
//! All window operations target the exact `HWND` of the GPUI `Window` (via `HasWindowHandle`)
//! and use strictly asynchronous Win32 APIs (`ShowWindowAsync`, `PostMessageW`) so they never
//! re-enter `window_procedure` synchronously while GPUI holds `App` mutably borrowed.

/// Decides whether the active `WM_KEYDOWN` must be yielded untouched back to GPUI's
/// `TranslateMessage` call so Windows IME handles keys like Backspace/Enter/Arrows
/// inside its composition box instead of deleting already-committed text.
pub fn should_yield_key_to_ime(
    imm_virtual_key: u32,
    comp_str_bytes: i32,
    candidate_list_bytes: u32,
) -> bool {
    const VK_PROCESSKEY: u32 = 0xE5;
    (imm_virtual_key != 0 && imm_virtual_key != VK_PROCESSKEY)
        || comp_str_bytes > 0
        || candidate_list_bytes > 0
}

#[cfg(windows)]
mod imp {
    use super::should_yield_key_to_ime;
    use crate::ui::terminal_links::validate_http_url;
    use gpui::Window;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::sync::atomic::{AtomicIsize, Ordering};

    type Hwnd = isize;
    type Himc = isize;
    const WM_CLOSE: u32 = 0x0010;
    const WM_SYSCOMMAND: u32 = 0x0112;
    const SC_MOVE: usize = 0xF010;
    const HTCAPTION: usize = 0x0002;
    const SW_SHOWNORMAL: i32 = 1;
    const SW_MINIMIZE: i32 = 6;
    const SW_MAXIMIZE: i32 = 3;
    const SW_RESTORE: i32 = 9;
    const GCS_COMPSTR: u32 = 0x0008;
    const ASFW_ANY: u32 = 0xFFFF_FFFF;

    static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetCapture() -> Hwnd;
        fn IsZoomed(hwnd: Hwnd) -> i32;
        fn IsIconic(hwnd: Hwnd) -> i32;
        fn ShowWindowAsync(hwnd: Hwnd, cmd_show: i32) -> i32;
        fn SetForegroundWindow(hwnd: Hwnd) -> i32;
        fn BringWindowToTop(hwnd: Hwnd) -> i32;
        fn AllowSetForegroundWindow(process_id: u32) -> i32;
        fn ReleaseCapture() -> i32;
        fn PostMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: Hwnd,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    #[link(name = "imm32")]
    unsafe extern "system" {
        fn ImmGetVirtualKey(hwnd: Hwnd) -> u32;
        fn ImmGetContext(hwnd: Hwnd) -> Himc;
        fn ImmReleaseContext(hwnd: Hwnd, himc: Himc) -> i32;
        fn ImmGetCompositionStringW(
            himc: Himc,
            index: u32,
            buf: *mut core::ffi::c_void,
            buf_len: u32,
        ) -> i32;
        fn ImmGetCandidateListW(
            himc: Himc,
            index: u32,
            buf: *mut core::ffi::c_void,
            buf_len: u32,
        ) -> u32;
    }

    fn hwnd_from_window(window: &Window) -> Option<Hwnd> {
        let handle = HasWindowHandle::window_handle(window).ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
            _ => None,
        }
    }

    pub fn register_main_window(window: &Window) {
        if let Some(hwnd) = hwnd_from_window(window) {
            MAIN_HWND.store(hwnd, Ordering::Relaxed);
        }
    }

    /// Restores (if minimized) and brings the existing `wmux` main window to the foreground.
    pub fn bring_main_window_to_foreground() {
        let hwnd = MAIN_HWND.load(Ordering::Relaxed);
        if hwnd == 0 {
            return;
        }
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindowAsync(hwnd, SW_RESTORE);
            }
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
        }
    }

    /// Called by short-lived Explorer/CLI launcher processes (`wmux open` / `--open-dir`) so the
    /// already-running background `wmux.exe` GUI process is allowed to claim foreground focus.
    pub fn allow_any_foreground_window() {
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
    }

    /// Safely opens a validated `http://` or `https://` URL in the default system browser.
    pub fn open_external_url(raw_url: &str) -> bool {
        let Some(url) = validate_http_url(raw_url) else {
            return false;
        };
        let op: Vec<u16> = "open\0".encode_utf16().collect();
        let mut target: Vec<u16> = url.encode_utf16().collect();
        target.push(0);
        let result = unsafe {
            ShellExecuteW(
                0,
                op.as_ptr(),
                target.as_ptr(),
                core::ptr::null(),
                core::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        result > 32
    }

    /// Returns true when the current `MouseDown` arrived via `WM_LBUTTONDOWN` (GPUI called
    /// `SetCapture(hwnd)`), as opposed to native `WM_NCLBUTTONDOWN(HTCAPTION)`.
    pub fn is_client_captured(window: &Window) -> bool {
        let Some(hwnd) = hwnd_from_window(window) else {
            return false;
        };
        unsafe { GetCapture() == hwnd }
    }

    /// Fallback async titlebar drag if a click reached `WM_LBUTTONDOWN` before `WM_NCHITTEST`
    /// returned `HTCAPTION`. Uses `PostMessageW(WM_SYSCOMMAND, SC_MOVE | HTCAPTION, 0)` so the
    /// modal move loop starts *after* GPUI finishes dispatching input and drops its `App` borrow.
    pub fn start_titlebar_drag_if_captured(window: &Window) -> bool {
        let Some(hwnd) = hwnd_from_window(window) else {
            return false;
        };
        unsafe {
            if GetCapture() == hwnd {
                ReleaseCapture();
                PostMessageW(hwnd, WM_SYSCOMMAND, SC_MOVE | HTCAPTION, 0);
                true
            } else {
                false
            }
        }
    }

    /// Releases mouse capture (if held) and asynchronously toggles maximize/restore.
    pub fn release_capture_and_toggle_maximize(window: &Window) {
        let Some(hwnd) = hwnd_from_window(window) else {
            return;
        };
        unsafe {
            if GetCapture() == hwnd {
                ReleaseCapture();
            }
            let cmd = if IsZoomed(hwnd) != 0 {
                SW_RESTORE
            } else {
                SW_MAXIMIZE
            };
            ShowWindowAsync(hwnd, cmd);
        }
    }

    pub fn toggle_maximize_window(window: &Window) {
        let Some(hwnd) = hwnd_from_window(window) else {
            return;
        };
        unsafe {
            let cmd = if IsZoomed(hwnd) != 0 {
                SW_RESTORE
            } else {
                SW_MAXIMIZE
            };
            ShowWindowAsync(hwnd, cmd);
        }
    }

    pub fn minimize_window(window: &Window) {
        let Some(hwnd) = hwnd_from_window(window) else {
            return;
        };
        unsafe {
            ShowWindowAsync(hwnd, SW_MINIMIZE);
        }
    }

    /// Posts `WM_CLOSE` asynchronously to this window so `DestroyWindow` -> `WM_DESTROY` ->
    /// `PostQuitMessage(0)` runs cleanly outside GPUI's input dispatch borrow.
    pub fn close_window(window: &Window) -> bool {
        let Some(hwnd) = hwnd_from_window(window) else {
            return false;
        };
        unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0 }
    }

    /// Returns true if the active Windows IME intercepted the current `WM_KEYDOWN`
    /// (`VK_PROCESSKEY`) or currently has an active composition string / candidate list.
    pub fn is_ime_processing_key(window: &Window) -> bool {
        let Some(hwnd) = hwnd_from_window(window) else {
            return false;
        };
        unsafe {
            let imm_vk = ImmGetVirtualKey(hwnd);
            let himc = ImmGetContext(hwnd);
            let (comp_len, cand_len) = if himc != 0 {
                let comp = ImmGetCompositionStringW(himc, GCS_COMPSTR, core::ptr::null_mut(), 0);
                let cand = ImmGetCandidateListW(himc, 0, core::ptr::null_mut(), 0);
                ImmReleaseContext(hwnd, himc);
                (comp, cand)
            } else {
                (0, 0)
            };
            should_yield_key_to_ime(imm_vk, comp_len, cand_len)
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use gpui::Window;

    pub fn register_main_window(_window: &Window) {}
    pub fn bring_main_window_to_foreground() {}
    pub fn allow_any_foreground_window() {}
    pub fn open_external_url(_raw_url: &str) -> bool {
        false
    }
    pub fn is_client_captured(_window: &Window) -> bool {
        false
    }
    pub fn start_titlebar_drag_if_captured(_window: &Window) -> bool {
        false
    }
    pub fn release_capture_and_toggle_maximize(_window: &Window) {}
    pub fn toggle_maximize_window(_window: &Window) {}
    pub fn minimize_window(_window: &Window) {}
    pub fn close_window(_window: &Window) -> bool {
        false
    }
    pub fn is_ime_processing_key(_window: &Window) -> bool {
        false
    }
}

pub use imp::{
    allow_any_foreground_window, bring_main_window_to_foreground, close_window,
    is_client_captured, is_ime_processing_key, minimize_window, open_external_url,
    register_main_window, release_capture_and_toggle_maximize, start_titlebar_drag_if_captured,
    toggle_maximize_window,
};
