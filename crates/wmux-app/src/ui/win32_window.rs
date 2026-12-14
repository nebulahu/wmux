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
    use std::collections::{HashMap, HashSet};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicIsize, Ordering};

    type Hwnd = isize;
    type Himc = isize;
    type Handle = isize;
    const INVALID_HANDLE_VALUE: Handle = -1;
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const WM_CLOSE: u32 = 0x0010;
    const WM_SETICON: u32 = 0x0080;
    const ICON_SMALL: usize = 0;
    const ICON_BIG: usize = 1;
    const IMAGE_ICON: u32 = 1;
    const LR_SHARED: u32 = 0x8000;
    const SM_CXICON: i32 = 11;
    const SM_CYICON: i32 = 12;
    const SM_CXSMICON: i32 = 49;
    const SM_CYSMICON: i32 = 50;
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
    static APP_JOB: OnceLock<Handle> = OnceLock::new();

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> Handle;
        fn Process32FirstW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> Handle;
        fn TerminateProcess(h_process: Handle, u_exit_code: u32) -> i32;
        fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: u32) -> u32;
        fn CloseHandle(h_object: Handle) -> i32;
        fn CreateJobObjectW(lp_job_attributes: *const core::ffi::c_void, lp_name: *const u16) -> Handle;
        fn SetInformationJobObject(
            h_job: Handle,
            job_object_info_class: i32,
            lp_job_object_info: *const core::ffi::c_void,
            cb_job_object_info_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> i32;
        fn GetModuleHandleW(lp_module_name: *const u16) -> Handle;
    }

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
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn LoadImageW(
            h_inst: Handle,
            name: *const u16,
            img_type: u32,
            cx: i32,
            cy: i32,
            fu_load: u32,
        ) -> Handle;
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
            apply_window_icon(hwnd);
        }
    }

    /// Loads the embedded `RT_GROUP_ICON` (ID = 1) from `wmux.exe` and assigns it to the
    /// GPUI Win32 `HWND` so the taskbar button and Alt+Tab switcher display the `wmux` logo.
    fn apply_window_icon(hwnd: Hwnd) {
        unsafe {
            let hinst = GetModuleHandleW(core::ptr::null());
            if hinst == 0 {
                return;
            }
            let icon_res = 1usize as *const u16;
            let big_w = GetSystemMetrics(SM_CXICON).max(32);
            let big_h = GetSystemMetrics(SM_CYICON).max(32);
            let hicon_big = LoadImageW(hinst, icon_res, IMAGE_ICON, big_w, big_h, LR_SHARED);
            if hicon_big != 0 {
                let _ = PostMessageW(hwnd, WM_SETICON, ICON_BIG, hicon_big);
            }
            let small_w = GetSystemMetrics(SM_CXSMICON).max(16);
            let small_h = GetSystemMetrics(SM_CYSMICON).max(16);
            let hicon_small = LoadImageW(hinst, icon_res, IMAGE_ICON, small_w, small_h, LR_SHARED);
            if hicon_small != 0 {
                let _ = PostMessageW(hwnd, WM_SETICON, ICON_SMALL, hicon_small);
            }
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

    /// Safely opens an existing local file with the system default external app,
    /// or reveals executable/script files in Explorer so clicking a file never executes it.
    pub fn open_file_in_external_app(raw_path: &str) -> bool {
        let trimmed = raw_path.trim().trim_matches('"').trim();
        let clean = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
        if clean.is_empty() {
            return false;
        }
        let path = std::path::Path::new(clean);
        if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
            return false;
        }
        let is_executable_ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .is_some_and(|ext| {
                matches!(
                    ext.as_str(),
                    "exe" | "com" | "bat" | "cmd" | "ps1" | "vbs" | "vbe" | "js" | "jse"
                        | "wsf" | "wsh" | "msi" | "msp" | "scr" | "pif" | "lnk" | "reg"
                )
            });
        if is_executable_ext {
            return std::process::Command::new("explorer.exe")
                .arg(format!("/select,{clean}"))
                .spawn()
                .is_ok();
        }
        let op: Vec<u16> = "open\0".encode_utf16().collect();
        let mut target: Vec<u16> = clean.encode_utf16().collect();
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

    /// Safely opens an existing local directory in Windows File Explorer (`ShellExecuteW("explore")`).
    /// Rejects non-existent paths and regular files so arbitrary executables can never be launched.
    pub fn open_folder_in_explorer(raw_dir: &str) -> bool {
        let trimmed = raw_dir.trim().trim_matches('"').trim();
        let clean = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
        if clean.is_empty() {
            return false;
        }
        let path = std::path::Path::new(clean);
        if !std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
            return false;
        }
        let op: Vec<u16> = "explore\0".encode_utf16().collect();
        let mut target: Vec<u16> = clean.encode_utf16().collect();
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

    fn get_or_init_app_job() -> Handle {
        *APP_JOB.get_or_init(|| unsafe {
            let job = CreateJobObjectW(core::ptr::null(), core::ptr::null());
            if job == 0 {
                return 0;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                &info as *const _ as *const core::ffi::c_void,
                core::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                0
            } else {
                job
            }
        })
    }

    /// Binds `wmuxd`'s PID to a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` handle owned by `wmux.exe`
    /// so even an abrupt `End Task` on `wmux.exe` causes the OS kernel to clean up `wmuxd` and
    /// all descendant shells.
    pub fn bind_pid_to_app_job(pid: u32) {
        let job = get_or_init_app_job();
        if job == 0 || pid == 0 || pid == std::process::id() {
            return;
        }
        unsafe {
            let h_proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if h_proc != 0 {
                let _ = AssignProcessToJobObject(job, h_proc);
                CloseHandle(h_proc);
            }
        }
    }

    pub fn is_process_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        unsafe {
            let h = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h == 0 {
                return false;
            }
            let wait = WaitForSingleObject(h, 0);
            CloseHandle(h);
            wait != WAIT_OBJECT_0
        }
    }

    pub fn terminate_process_tree(root_pid: u32) {
        if root_pid == 0 || root_pid == std::process::id() {
            return;
        }
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
            if snap != INVALID_HANDLE_VALUE && snap != 0 {
                let mut entry: ProcessEntry32W = core::mem::zeroed();
                entry.dw_size = core::mem::size_of::<ProcessEntry32W>() as u32;
                if Process32FirstW(snap, &mut entry) != 0 {
                    loop {
                        children_map
                            .entry(entry.th32_parent_process_id)
                            .or_default()
                            .push(entry.th32_process_id);
                        if Process32NextW(snap, &mut entry) == 0 {
                            break;
                        }
                    }
                }
                CloseHandle(snap);
            }

            let mut to_kill = Vec::new();
            let mut visited = HashSet::new();
            collect_descendants(root_pid, &children_map, &mut visited, &mut to_kill);

            for pid in to_kill {
                if pid == std::process::id() {
                    continue;
                }
                let h_proc = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if h_proc != 0 {
                    let _ = TerminateProcess(h_proc, 1);
                    CloseHandle(h_proc);
                }
            }
        }
    }

    fn collect_descendants(
        pid: u32,
        children_map: &HashMap<u32, Vec<u32>>,
        visited: &mut HashSet<u32>,
        out: &mut Vec<u32>,
    ) {
        if !visited.insert(pid) {
            return;
        }
        if let Some(kids) = children_map.get(&pid) {
            for &kid in kids {
                collect_descendants(kid, children_map, visited, out);
            }
        }
        out.push(pid);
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
    pub fn open_file_in_external_app(_raw_path: &str) -> bool {
        false
    }
    pub fn open_folder_in_explorer(_raw_dir: &str) -> bool {
        false
    }
    pub fn bind_pid_to_app_job(_pid: u32) {}
    pub fn is_process_alive(_pid: u32) -> bool {
        false
    }
    pub fn terminate_process_tree(_root_pid: u32) {}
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
    allow_any_foreground_window, bind_pid_to_app_job, bring_main_window_to_foreground,
    close_window, is_client_captured, is_ime_processing_key, is_process_alive, minimize_window,
    open_external_url, open_file_in_external_app, open_folder_in_explorer, register_main_window,
    release_capture_and_toggle_maximize,
    start_titlebar_drag_if_captured, terminate_process_tree, toggle_maximize_window,
};
