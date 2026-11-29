//! Direct Win32 window control helpers for custom frameless GPUI titlebars.
//!
//! All window operations target the exact `HWND` of the GPUI `Window` (via `HasWindowHandle`)
//! and use strictly asynchronous Win32 APIs (`ShowWindowAsync`, `PostMessageW`) so they never
//! re-enter `window_procedure` synchronously while GPUI holds `App` mutably borrowed.

#[cfg(windows)]
mod imp {
    use gpui::Window;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    type Hwnd = isize;
    const WM_CLOSE: u32 = 0x0010;
    const WM_SYSCOMMAND: u32 = 0x0112;
    const SC_MOVE: usize = 0xF010;
    const HTCAPTION: usize = 0x0002;
    const SW_MINIMIZE: i32 = 6;
    const SW_MAXIMIZE: i32 = 3;
    const SW_RESTORE: i32 = 9;

    unsafe extern "system" {
        fn GetCapture() -> Hwnd;
        fn IsZoomed(hwnd: Hwnd) -> i32;
        fn ShowWindowAsync(hwnd: Hwnd, cmd_show: i32) -> i32;
        fn ReleaseCapture() -> i32;
        fn PostMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
    }

    fn hwnd_from_window(window: &Window) -> Option<Hwnd> {
        let handle = HasWindowHandle::window_handle(window).ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
            _ => None,
        }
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
}

#[cfg(not(windows))]
mod imp {
    use gpui::Window;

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
}

pub use imp::{
    close_window, is_client_captured, minimize_window, release_capture_and_toggle_maximize,
    start_titlebar_drag_if_captured, toggle_maximize_window,
};
