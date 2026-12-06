use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

pub const DEFAULT_CLASSES_PREFIX: &str = r"Software\Classes";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplorerMenuEntry {
    pub subkey: String,
    pub label: String,
    pub icon: String,
    pub command: String,
}

/// Builds the three per-user (`HKCU`) Windows Explorer context menu entries:
/// 1. Folder background right-click (`Directory\Background\shell\wmux`)
/// 2. Folder item right-click (`Directory\shell\wmux`)
/// 3. Drive root right-click (`Drive\shell\wmux`)
///
/// Uses `"%V\."` / `"%1\."` so paths ending in a backslash (like drive root `D:\`)
/// expand to `"D:\\."` instead of `"D:\"` (which would otherwise escape the closing quote).
pub fn build_explorer_menu_entries(classes_prefix: &str, wmux_exe: &Path) -> Vec<ExplorerMenuEntry> {
    let prefix = classes_prefix.trim_end_matches('\\');
    let exe_str = wmux_exe.to_string_lossy();
    let icon = format!("\"{exe_str}\",0");

    vec![
        ExplorerMenuEntry {
            subkey: format!(r"{prefix}\Directory\Background\shell\wmux"),
            label: "在此处打开 wmux".to_string(),
            icon: icon.clone(),
            command: format!("\"{exe_str}\" --open-dir \"%V\\.\""),
        },
        ExplorerMenuEntry {
            subkey: format!(r"{prefix}\Directory\shell\wmux"),
            label: "在 wmux 中打开".to_string(),
            icon: icon.clone(),
            command: format!("\"{exe_str}\" --open-dir \"%1\\.\""),
        },
        ExplorerMenuEntry {
            subkey: format!(r"{prefix}\Drive\shell\wmux"),
            label: "在 wmux 中打开".to_string(),
            icon,
            command: format!("\"{exe_str}\" --open-dir \"%1\\.\""),
        },
    ]
}

pub fn resolve_wmux_gui_exe() -> Result<PathBuf> {
    if let Ok(current) = std::env::current_exe() {
        // Prefer canonicalized target first so WinGet/Scoop symlink shims resolve to the real install dir.
        let candidates = [std::fs::canonicalize(&current).ok(), Some(current)];
        for candidate in candidates.into_iter().flatten() {
            if candidate
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("wmux.exe"))
                && candidate.is_file()
            {
                return Ok(strip_verbatim_prefix(&candidate));
            }
            if let Some(parent) = candidate.parent() {
                let sibling = parent.join("wmux.exe");
                if sibling.is_file() {
                    return Ok(strip_verbatim_prefix(&sibling));
                }
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("wmux.exe");
            if candidate.is_file() {
                return Ok(strip_verbatim_prefix(&candidate));
            }
        }
    }
    bail!("could not locate wmux.exe to register Explorer context menu")
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

pub fn install_context_menu(wmux_exe: Option<&Path>) -> Result<PathBuf> {
    let resolved;
    let exe = match wmux_exe {
        Some(p) => p,
        None => {
            resolved = resolve_wmux_gui_exe()?;
            &resolved
        }
    };
    install_context_menu_under(DEFAULT_CLASSES_PREFIX, exe)?;
    Ok(exe.to_path_buf())
}

pub fn uninstall_context_menu() -> Result<()> {
    uninstall_context_menu_under(DEFAULT_CLASSES_PREFIX)
}

pub fn is_context_menu_installed() -> bool {
    is_context_menu_installed_under(DEFAULT_CLASSES_PREFIX)
}

#[cfg(windows)]
mod win_reg {
    use super::{ExplorerMenuEntry, build_explorer_menu_entries};
    use anyhow::{Result, bail};
    use std::path::Path;

    type Hkey = isize;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as i32 as isize;
    const KEY_READ: u32 = 0x20019;
    const KEY_WRITE: u32 = 0x20006;
    const REG_OPTION_NON_VOLATILE: u32 = 0;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegCreateKeyExW(
            hkey: Hkey,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *const u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const core::ffi::c_void,
            phk_result: *mut Hkey,
            lpdw_disposition: *mut u32,
        ) -> i32;

        fn RegOpenKeyExW(
            hkey: Hkey,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut Hkey,
        ) -> i32;

        fn RegSetValueExW(
            hkey: Hkey,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;

        fn RegDeleteTreeW(hkey: Hkey, lp_sub_key: *const u16) -> i32;

        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        let mut v: Vec<u16> = s.encode_utf16().collect();
        v.push(0);
        v
    }

    fn set_sz_value(hkey: Hkey, name: Option<&str>, value: &str) -> Result<()> {
        let name_wide = name.map(to_wide_null);
        let val_wide = to_wide_null(value);
        let byte_len = (val_wide.len() * 2) as u32;
        let status = unsafe {
            RegSetValueExW(
                hkey,
                name_wide
                    .as_ref()
                    .map_or(core::ptr::null(), |v| v.as_ptr()),
                0,
                REG_SZ,
                val_wide.as_ptr() as *const u8,
                byte_len,
            )
        };
        if status != ERROR_SUCCESS {
            bail!("RegSetValueExW failed with Win32 error {status}");
        }
        Ok(())
    }

    fn write_entry(entry: &ExplorerMenuEntry) -> Result<()> {
        let subkey_w = to_wide_null(&entry.subkey);
        let mut hkey: Hkey = 0;
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                core::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                core::ptr::null(),
                &mut hkey,
                core::ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            bail!("RegCreateKeyExW({}) failed with Win32 error {status}", entry.subkey);
        }
        let res: Result<()> = (|| {
            set_sz_value(hkey, None, &entry.label)?;
            set_sz_value(hkey, Some("Icon"), &entry.icon)?;
            Ok(())
        })();
        unsafe {
            RegCloseKey(hkey);
        }
        res?;

        let cmd_subkey = format!(r"{}\command", entry.subkey);
        let cmd_subkey_w = to_wide_null(&cmd_subkey);
        let mut hcmd: Hkey = 0;
        let cmd_status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                cmd_subkey_w.as_ptr(),
                0,
                core::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                core::ptr::null(),
                &mut hcmd,
                core::ptr::null_mut(),
            )
        };
        if cmd_status != ERROR_SUCCESS {
            bail!("RegCreateKeyExW({cmd_subkey}) failed with Win32 error {cmd_status}");
        }
        let cmd_res = set_sz_value(hcmd, None, &entry.command);
        unsafe {
            RegCloseKey(hcmd);
        }
        cmd_res
    }

    pub fn install_context_menu_under(classes_prefix: &str, wmux_exe: &Path) -> Result<()> {
        for entry in build_explorer_menu_entries(classes_prefix, wmux_exe) {
            write_entry(&entry)?;
        }
        Ok(())
    }

    pub fn uninstall_context_menu_under(classes_prefix: &str) -> Result<()> {
        let dummy = Path::new("wmux.exe");
        for entry in build_explorer_menu_entries(classes_prefix, dummy) {
            let subkey_w = to_wide_null(&entry.subkey);
            let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, subkey_w.as_ptr()) };
            if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
                bail!("RegDeleteTreeW({}) failed with Win32 error {status}", entry.subkey);
            }
        }
        Ok(())
    }

    pub fn is_context_menu_installed_under(classes_prefix: &str) -> bool {
        let prefix = classes_prefix.trim_end_matches('\\');
        let check_key = format!(r"{prefix}\Directory\Background\shell\wmux\command");
        let wide = to_wide_null(&check_key);
        let mut hkey: Hkey = 0;
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                wide.as_ptr(),
                0,
                KEY_READ,
                &mut hkey,
            )
        };
        if status == ERROR_SUCCESS {
            unsafe {
                RegCloseKey(hkey);
            }
            true
        } else {
            false
        }
    }
}

#[cfg(not(windows))]
mod win_reg {
    use anyhow::Result;
    use std::path::Path;

    pub fn install_context_menu_under(_classes_prefix: &str, _wmux_exe: &Path) -> Result<()> {
        Ok(())
    }
    pub fn uninstall_context_menu_under(_classes_prefix: &str) -> Result<()> {
        Ok(())
    }
    pub fn is_context_menu_installed_under(_classes_prefix: &str) -> bool {
        false
    }
}

pub use win_reg::{
    install_context_menu_under, is_context_menu_installed_under, uninstall_context_menu_under,
};
