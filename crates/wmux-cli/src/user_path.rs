use crate::context_menu::resolve_wmux_gui_exe;
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

pub const DEFAULT_ENV_SUBKEY: &str = "Environment";

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Normalizes a Windows PATH entry for case-insensitive, slash/quote/trailing-backslash-tolerant comparison.
pub fn normalize_path_entry(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let cleaned = trimmed.replace('/', "\\");
    // Preserve drive roots like `C:\` (even if given as `C:\\`), strip trailing backslashes from normal directories.
    let without_trailing = cleaned.trim_end_matches('\\');
    let normalized = if without_trailing.len() == 2 && without_trailing.as_bytes()[1] == b':' {
        format!("{without_trailing}\\")
    } else {
        without_trailing.to_string()
    };
    normalized.to_ascii_lowercase()
}

pub fn contains_dir_in_path(path_value: &str, target_dir: &Path) -> bool {
    let target_norm = normalize_path_entry(&strip_verbatim_prefix(target_dir).to_string_lossy());
    if target_norm.is_empty() {
        return false;
    }
    path_value
        .split(';')
        .any(|entry| normalize_path_entry(entry) == target_norm)
}

/// Idempotently appends `target_dir` to a semicolon-delimited Windows PATH string.
/// Returns `(updated_path, changed)`. Never duplicates or truncates existing entries.
pub fn add_dir_to_path_value(existing: &str, target_dir: &Path) -> Result<(String, bool)> {
    let clean_dir = strip_verbatim_prefix(target_dir);
    let dir_str = clean_dir.to_string_lossy().trim().to_string();
    if dir_str.is_empty() {
        bail!("install directory path is empty");
    }
    if dir_str.contains(';') || dir_str.contains('"') || dir_str.chars().any(char::is_control) {
        bail!("install directory path contains illegal PATH separator, quote, or control characters");
    }
    if contains_dir_in_path(existing, &clean_dir) {
        return Ok((existing.to_string(), false));
    }
    let trimmed_existing = existing.trim_end_matches(';');
    let next = if trimmed_existing.is_empty() {
        dir_str
    } else {
        format!("{trimmed_existing};{dir_str}")
    };
    Ok((next, true))
}

/// Removes all entries matching `target_dir` (case-insensitive, trailing-slash tolerant)
/// from a semicolon-delimited Windows PATH string while preserving all other entries verbatim.
pub fn remove_dir_from_path_value(existing: &str, target_dir: &Path) -> (String, bool) {
    let target_norm = normalize_path_entry(&strip_verbatim_prefix(target_dir).to_string_lossy());
    if target_norm.is_empty() {
        return (existing.to_string(), false);
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut changed = false;
    for raw in existing.split(';') {
        if raw.is_empty() {
            continue;
        }
        if normalize_path_entry(raw) == target_norm {
            changed = true;
        } else {
            kept.push(raw);
        }
    }
    if !changed {
        (existing.to_string(), false)
    } else {
        (kept.join(";"), true)
    }
}

pub fn resolve_wmux_install_dir() -> Result<PathBuf> {
    let exe = resolve_wmux_gui_exe()?;
    let parent = exe
        .parent()
        .ok_or_else(|| anyhow::anyhow!("cannot determine parent directory of {}", exe.display()))?;
    Ok(strip_verbatim_prefix(parent))
}

pub fn install_user_path(dir: Option<&Path>) -> Result<(PathBuf, bool)> {
    let resolved = match dir {
        Some(p) => strip_verbatim_prefix(p),
        None => resolve_wmux_install_dir()?,
    };
    let changed = install_user_path_under(DEFAULT_ENV_SUBKEY, &resolved)?;
    Ok((resolved, changed))
}

pub fn uninstall_user_path(dir: Option<&Path>) -> Result<(PathBuf, bool)> {
    let resolved = match dir {
        Some(p) => strip_verbatim_prefix(p),
        None => resolve_wmux_install_dir()?,
    };
    let changed = uninstall_user_path_under(DEFAULT_ENV_SUBKEY, &resolved)?;
    Ok((resolved, changed))
}

pub fn is_user_path_installed(dir: Option<&Path>) -> bool {
    let resolved = match dir {
        Some(p) => strip_verbatim_prefix(p),
        None => match resolve_wmux_install_dir() {
            Ok(d) => d,
            Err(_) => return false,
        },
    };
    is_user_path_installed_under(DEFAULT_ENV_SUBKEY, &resolved)
}

#[cfg(windows)]
mod win_env {
    use super::{
        DEFAULT_ENV_SUBKEY, add_dir_to_path_value, contains_dir_in_path,
        remove_dir_from_path_value,
    };
    use anyhow::{Result, bail};
    use std::path::Path;

    type Hkey = isize;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as i32 as isize;
    const MAX_PATH_REG_BYTES: usize = 1024 * 1024;
    const KEY_READ: u32 = 0x20019;
    const KEY_WRITE: u32 = 0x20006;
    const REG_OPTION_NON_VOLATILE: u32 = 0;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    const HWND_BROADCAST: isize = 0xFFFF;
    const WM_SETTINGCHANGE: u32 = 0x001A;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;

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

        fn RegQueryValueExW(
            hkey: Hkey,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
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

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SendMessageTimeoutW(
            hwnd: isize,
            msg: u32,
            wparam: usize,
            lparam: isize,
            fu_flags: u32,
            u_timeout: u32,
            lpdw_result: *mut usize,
        ) -> isize;
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        let mut v: Vec<u16> = s.encode_utf16().collect();
        v.push(0);
        v
    }

    fn read_path_value(hkey: Hkey) -> Result<(String, u32)> {
        let name_w = to_wide_null("Path");
        let mut reg_type: u32 = REG_EXPAND_SZ;
        let mut byte_len: u32 = 0;
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                core::ptr::null_mut(),
                &mut reg_type,
                core::ptr::null_mut(),
                &mut byte_len,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok((String::new(), REG_EXPAND_SZ));
        }
        if status != ERROR_SUCCESS {
            bail!("RegQueryValueExW(Path) failed with Win32 error {status}");
        }
        let preserved_type = if reg_type == REG_SZ || reg_type == REG_EXPAND_SZ {
            reg_type
        } else {
            REG_EXPAND_SZ
        };
        if byte_len == 0 {
            return Ok((String::new(), preserved_type));
        }
        if (byte_len as usize) > MAX_PATH_REG_BYTES {
            bail!("HKCU\\Environment\\Path exceeds 1 MiB safety limit");
        }
        let u16_len = (byte_len as usize).div_ceil(2);
        let mut buf: Vec<u16> = vec![0; u16_len];
        let mut read_bytes = u32::try_from(buf.len() * 2)
            .map_err(|_| anyhow::anyhow!("PATH buffer size overflow"))?;
        let status2 = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                core::ptr::null_mut(),
                &mut reg_type,
                buf.as_mut_ptr() as *mut u8,
                &mut read_bytes,
            )
        };
        if status2 != ERROR_SUCCESS {
            bail!("RegQueryValueExW(Path, data) failed with Win32 error {status2}");
        }
        let valid_u16s = (read_bytes as usize / 2).min(buf.len());
        let slice = &buf[..valid_u16s];
        let trimmed = match slice.iter().position(|&c| c == 0) {
            Some(pos) => &slice[..pos],
            None => slice,
        };
        Ok((String::from_utf16_lossy(trimmed), preserved_type))
    }

    fn write_path_value(hkey: Hkey, value: &str, reg_type: u32) -> Result<()> {
        let name_w = to_wide_null("Path");
        let val_w = to_wide_null(value);
        let byte_len = (val_w.len() * 2) as u32;
        let status = unsafe {
            RegSetValueExW(
                hkey,
                name_w.as_ptr(),
                0,
                reg_type,
                val_w.as_ptr() as *const u8,
                byte_len,
            )
        };
        if status != ERROR_SUCCESS {
            bail!("RegSetValueExW(Path) failed with Win32 error {status}");
        }
        Ok(())
    }

    fn broadcast_environment_change() {
        let env_w = to_wide_null("Environment");
        let mut result: usize = 0;
        unsafe {
            let _ = SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                env_w.as_ptr() as isize,
                SMTO_ABORTIFHUNG,
                3000,
                &mut result,
            );
        }
    }

    pub fn install_user_path_under(subkey: &str, dir: &Path) -> Result<bool> {
        let subkey_w = to_wide_null(subkey);
        let mut hkey: Hkey = 0;
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                core::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                core::ptr::null(),
                &mut hkey,
                core::ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            bail!("RegCreateKeyExW({subkey}) failed with Win32 error {status}");
        }
        let res = (|| -> Result<bool> {
            let (existing, reg_type) = read_path_value(hkey)?;
            let (updated, changed) = add_dir_to_path_value(&existing, dir)?;
            if changed {
                write_path_value(hkey, &updated, reg_type)?;
            }
            Ok(changed)
        })();
        unsafe {
            RegCloseKey(hkey);
        }
        let changed = res?;
        if changed && subkey.eq_ignore_ascii_case(DEFAULT_ENV_SUBKEY) {
            broadcast_environment_change();
        }
        Ok(changed)
    }

    pub fn uninstall_user_path_under(subkey: &str, dir: &Path) -> Result<bool> {
        let subkey_w = to_wide_null(subkey);
        let mut hkey: Hkey = 0;
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_READ | KEY_WRITE,
                &mut hkey,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if status != ERROR_SUCCESS {
            bail!("RegOpenKeyExW({subkey}) failed with Win32 error {status}");
        }
        let res = (|| -> Result<bool> {
            let (existing, reg_type) = read_path_value(hkey)?;
            let (updated, changed) = remove_dir_from_path_value(&existing, dir);
            if changed {
                write_path_value(hkey, &updated, reg_type)?;
            }
            Ok(changed)
        })();
        unsafe {
            RegCloseKey(hkey);
        }
        let changed = res?;
        if changed && subkey.eq_ignore_ascii_case(DEFAULT_ENV_SUBKEY) {
            broadcast_environment_change();
        }
        Ok(changed)
    }

    pub fn is_user_path_installed_under(subkey: &str, dir: &Path) -> bool {
        let subkey_w = to_wide_null(subkey);
        let mut hkey: Hkey = 0;
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_READ,
                &mut hkey,
            )
        };
        if status != ERROR_SUCCESS {
            return false;
        }
        let present = read_path_value(hkey)
            .map(|(val, _)| contains_dir_in_path(&val, dir))
            .unwrap_or(false);
        unsafe {
            RegCloseKey(hkey);
        }
        present
    }

    /// Test helper to clean up temporary registry subkeys strictly under `HKCU\Software\wmux_test_*`.
    pub fn delete_test_subkey(subkey: &str) {
        if !subkey.starts_with(r"Software\wmux_test_") {
            return;
        }
        let subkey_w = to_wide_null(subkey);
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, subkey_w.as_ptr());
        }
    }
}

#[cfg(not(windows))]
mod win_env {
    use anyhow::{Result, bail};
    use std::path::Path;

    pub fn install_user_path_under(_subkey: &str, _dir: &Path) -> Result<bool> {
        bail!("HKCU\\Environment\\Path management is only supported on Windows")
    }

    pub fn uninstall_user_path_under(_subkey: &str, _dir: &Path) -> Result<bool> {
        bail!("HKCU\\Environment\\Path management is only supported on Windows")
    }

    pub fn is_user_path_installed_under(_subkey: &str, _dir: &Path) -> bool {
        false
    }

    pub fn delete_test_subkey(_subkey: &str) {}
}

pub use win_env::{
    delete_test_subkey, install_user_path_under, is_user_path_installed_under,
    uninstall_user_path_under,
};
