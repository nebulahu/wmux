use crate::context_menu::resolve_wmux_gui_exe;
use crate::project_config::sha256_hex;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::path::{Path, PathBuf};

pub const GITHUB_REPO_OWNER: &str = "nebulahu";
pub const GITHUB_REPO_NAME: &str = "wmux";
pub const LATEST_RELEASE_PAGE_URL: &str = "https://github.com/nebulahu/wmux/releases/latest";

const MAX_API_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_SHA_RESPONSE_BYTES: usize = 4 * 1024;
const MAX_ZIP_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024; // 64 MiB safety cap
const MIN_EXE_BYTES: u64 = 512 * 1024; // 512 KiB sanity lower bound
const MAX_EXE_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB sanity upper bound

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseUpdateInfo {
    pub latest_version: String,
    pub tag_name: String,
    pub html_url: String,
    pub zip_url: String,
    pub sha256_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zip_api_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256_api_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SelfUpdateReport {
    pub previous_version: String,
    pub new_version: String,
    pub tag_name: String,
    pub installed_exe: PathBuf,
    pub sha256_hex: String,
}

/// Parses a stable SemVer string like `"v0.7.1"` or `"0.7.0"` into `(major, minor, patch)`.
/// Returns `None` for pre-release tags (containing `-`) or malformed strings.
pub fn parse_stable_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let without_build = stripped.split('+').next().unwrap_or(stripped);
    if without_build.contains('-') {
        return None;
    }
    let mut parts = without_build.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Returns true iff `candidate` is a valid stable SemVer strictly greater than `current`.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let Some(cur) = parse_stable_semver(current) else {
        return false;
    };
    let Some(cand) = parse_stable_semver(candidate) else {
        return false;
    };
    cand > cur
}

/// Parses a standard `.sha256` sidecar file (`<64-hex>  <filename>`) and returns lowercase 64-char hex.
pub fn parse_sha256_sidecar(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let token = trimmed
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow::anyhow!("empty .sha256 checksum file"))?;
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("malformed .sha256 checksum (expected 64 hex characters)");
    }
    Ok(token.to_ascii_lowercase())
}

/// Parses GitHub's `/releases/latest` JSON payload and returns `Some(ReleaseUpdateInfo)`
/// only if a strictly newer stable version is published.
pub fn parse_github_latest_release(
    current_version: &str,
    json_bytes: &[u8],
) -> Result<Option<ReleaseUpdateInfo>> {
    let val: serde_json::Value = serde_json::from_slice(json_bytes)?;
    if val.get("draft").and_then(|v| v.as_bool()).unwrap_or(false)
        || val
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    {
        return Ok(None);
    }
    let Some(tag_name) = val.get("tag_name").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    let Some((major, minor, patch)) = parse_stable_semver(tag_name) else {
        return Ok(None);
    };
    if !is_newer_version(current_version, tag_name) {
        return Ok(None);
    }
    let clean_ver = format!("{major}.{minor}.{patch}");
    let clean_tag = format!("v{major}.{minor}.{patch}");
    let expected_prefix =
        format!("https://github.com/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases/");
    let html_url = val
        .get("html_url")
        .and_then(|v| v.as_str())
        .filter(|u| {
            u.starts_with(&expected_prefix)
                && !u.contains("..")
                && !u.chars().any(|c| c.is_control() || c.is_whitespace())
        })
        .unwrap_or(LATEST_RELEASE_PAGE_URL)
        .to_string();

    let asset_name = format!("wmux-{clean_tag}-windows-x64.zip");
    let sha_asset_name = format!("{asset_name}.sha256");
    let zip_url = format!(
        "https://github.com/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases/download/{clean_tag}/{asset_name}"
    );
    let sha256_url = format!("{zip_url}.sha256");

    let api_asset_prefix =
        format!("https://api.github.com/repos/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases/assets/");
    let find_api_asset_url = |target_name: &str| -> Option<String> {
        val.get("assets")?.as_array()?.iter().find_map(|a| {
            let name = a.get("name")?.as_str()?;
            if !name.eq_ignore_ascii_case(target_name) {
                return None;
            }
            let api_url = a.get("url")?.as_str()?;
            if api_url.starts_with(&api_asset_prefix)
                && !api_url.contains("..")
                && !api_url.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                Some(api_url.to_string())
            } else {
                None
            }
        })
    };
    let zip_api_url = find_api_asset_url(&asset_name);
    let sha256_api_url = find_api_asset_url(&sha_asset_name);

    Ok(Some(ReleaseUpdateInfo {
        latest_version: clean_ver,
        tag_name: clean_tag,
        html_url,
        zip_url,
        sha256_url,
        zip_api_url,
        sha256_api_url,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedHttpsUrl {
    host: String,
    port: u16,
    path: String,
}

fn parse_allowed_github_https_url(url: &str) -> Result<ParsedHttpsUrl> {
    let Some(rest) = url.strip_prefix("https://") else {
        bail!("refusing non-HTTPS update URL");
    };
    if rest.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("invalid whitespace or control char in update URL");
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.contains('@') || path.contains("..") {
        bail!("disallowed authority or traversal in update URL");
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().context("invalid port in URL")?),
        None => (authority, 443),
    };
    let lower_host = host.to_ascii_lowercase();
    if !matches!(lower_host.as_str(), "api.github.com" | "github.com") {
        bail!("refusing untrusted update host `{host}`");
    }
    Ok(ParsedHttpsUrl {
        host: lower_host,
        port,
        path: path.to_string(),
    })
}

fn resolve_optional_github_token() -> Option<String> {
    for var in ["WMUX_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(|c| c.is_control()) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(windows)]
fn winhttp_https_get(
    url: &str,
    user_agent: &str,
    accept: &str,
    bearer_token: Option<&str>,
    max_bytes: usize,
    receive_timeout_ms: i32,
) -> Result<Vec<u8>> {
    type HInternet = *mut core::ffi::c_void;
    const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
    const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
    const WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP: u32 = 1;

    #[link(name = "winhttp")]
    unsafe extern "system" {
        fn WinHttpOpen(
            psz_agent_w: *const u16,
            dw_access_type: u32,
            psz_proxy_w: *const u16,
            psz_proxy_bypass_w: *const u16,
            dw_flags: u32,
        ) -> HInternet;
        fn WinHttpSetTimeouts(
            h_internet: HInternet,
            n_resolve_timeout: i32,
            n_connect_timeout: i32,
            n_send_timeout: i32,
            n_receive_timeout: i32,
        ) -> i32;
        fn WinHttpSetOption(
            h_internet: HInternet,
            dw_option: u32,
            lp_buffer: *const core::ffi::c_void,
            dw_buffer_length: u32,
        ) -> i32;
        fn WinHttpConnect(
            h_session: HInternet,
            pswz_server_name: *const u16,
            n_server_port: u16,
            dw_reserved: u32,
        ) -> HInternet;
        fn WinHttpOpenRequest(
            h_connect: HInternet,
            pwsz_verb: *const u16,
            pwsz_object_name: *const u16,
            pwsz_version: *const u16,
            pwsz_referrer: *const u16,
            ppwsz_accept_types: *const *const u16,
            dw_flags: u32,
        ) -> HInternet;
        fn WinHttpSendRequest(
            h_request: HInternet,
            lpsz_headers: *const u16,
            dw_headers_length: u32,
            lp_optional: *const core::ffi::c_void,
            dw_optional_length: u32,
            dw_total_length: u32,
            dw_context: usize,
        ) -> i32;
        fn WinHttpReceiveResponse(
            h_request: HInternet,
            lp_reserved: *mut core::ffi::c_void,
        ) -> i32;
        fn WinHttpQueryHeaders(
            h_request: HInternet,
            dw_info_level: u32,
            pwsz_name: *const u16,
            lp_buffer: *mut core::ffi::c_void,
            lpdw_buffer_length: *mut u32,
            lpdw_index: *mut u32,
        ) -> i32;
        fn WinHttpReadData(
            h_request: HInternet,
            lp_buffer: *mut core::ffi::c_void,
            dw_number_of_bytes_to_read: u32,
            lpdw_number_of_bytes_read: *mut u32,
        ) -> i32;
        fn WinHttpCloseHandle(h_internet: HInternet) -> i32;
    }

    struct HandleGuard(HInternet);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    fn wide_null(s: &str) -> Vec<u16> {
        let mut v: Vec<u16> = s.encode_utf16().collect();
        v.push(0);
        v
    }

    let parsed = parse_allowed_github_https_url(url)?;
    let agent_w = wide_null(user_agent);
    let session = HandleGuard(unsafe {
        WinHttpOpen(
            agent_w.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            core::ptr::null(),
            core::ptr::null(),
            0,
        )
    });
    if session.0.is_null() {
        bail!("WinHttpOpen failed");
    }
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, 4_000, 6_000, 6_000, receive_timeout_ms);
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
        let _ = WinHttpSetOption(
            session.0,
            WINHTTP_OPTION_REDIRECT_POLICY,
            &policy as *const u32 as *const core::ffi::c_void,
            core::mem::size_of::<u32>() as u32,
        );
    }

    let host_w = wide_null(&parsed.host);
    let connect =
        HandleGuard(unsafe { WinHttpConnect(session.0, host_w.as_ptr(), parsed.port, 0) });
    if connect.0.is_null() {
        bail!("WinHttpConnect failed for {}", parsed.host);
    }

    let verb_w = wide_null("GET");
    let path_w = wide_null(&parsed.path);
    let request = HandleGuard(unsafe {
        WinHttpOpenRequest(
            connect.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    });
    if request.0.is_null() {
        bail!("WinHttpOpenRequest failed");
    }

    let mut headers_str = format!("Accept: {accept}\r\n");
    if let Some(tok) = bearer_token
        && parsed.host == "api.github.com"
    {
        headers_str.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    let headers_w = wide_null(&headers_str);
    let sent = unsafe {
        WinHttpSendRequest(
            request.0,
            headers_w.as_ptr(),
            (headers_w.len() - 1) as u32,
            core::ptr::null(),
            0,
            0,
            0,
        )
    };
    if sent == 0 {
        bail!("HTTPS request failed for {url}");
    }
    if unsafe { WinHttpReceiveResponse(request.0, core::ptr::null_mut()) } == 0 {
        bail!("timed out waiting for response from {url}");
    }

    let mut status_code: u32 = 0;
    let mut status_len = core::mem::size_of::<u32>() as u32;
    let header_ok = unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            core::ptr::null(),
            &mut status_code as *mut u32 as *mut core::ffi::c_void,
            &mut status_len,
            core::ptr::null_mut(),
        )
    };
    if header_ok == 0 {
        bail!("WinHttpQueryHeaders(STATUS_CODE) failed");
    }
    if !(200..300).contains(&status_code) {
        if status_code == 404 && bearer_token.is_none() {
            bail!(
                "HTTP 404 fetching {url}（若仓库为私有仓库，请设置环境变量 GITHUB_TOKEN 或 WMUX_GITHUB_TOKEN，或将仓库设为公开）"
            );
        }
        bail!("HTTP {status_code} fetching {url}");
    }

    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let mut read_bytes: u32 = 0;
        let ok = unsafe {
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr() as *mut core::ffi::c_void,
                chunk.len() as u32,
                &mut read_bytes,
            )
        };
        if ok == 0 {
            bail!("WinHttpReadData failed while reading {url}");
        }
        if read_bytes == 0 {
            break;
        }
        if out.len() + (read_bytes as usize) > max_bytes {
            bail!("response from {url} exceeded {max_bytes} byte safety limit");
        }
        out.extend_from_slice(&chunk[..read_bytes as usize]);
    }
    Ok(out)
}

#[cfg(not(windows))]
fn winhttp_https_get(
    _url: &str,
    _user_agent: &str,
    _accept: &str,
    _bearer_token: Option<&str>,
    _max_bytes: usize,
    _receive_timeout_ms: i32,
) -> Result<Vec<u8>> {
    bail!("self-update WinHTTP transport is only supported on Windows")
}

/// Checks GitHub Releases for a newer stable version of wmux.
pub fn check_latest_github_release(current_version: &str) -> Result<Option<ReleaseUpdateInfo>> {
    let url = format!(
        "https://api.github.com/repos/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases/latest"
    );
    let ua = format!("wmux/{current_version}");
    let token = resolve_optional_github_token();
    let body = winhttp_https_get(
        &url,
        &ua,
        "application/vnd.github+json",
        token.as_deref(),
        MAX_API_RESPONSE_BYTES,
        5_000,
    )?;
    parse_github_latest_release(current_version, &body)
}

/// Validates an extracted Windows executable (regular non-symlink file, reasonable size, `MZ` PE header).
pub fn validate_extracted_windows_exe(exe_path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(exe_path)
        .with_context(|| format!("missing extracted binary {}", exe_path.display()))?;
    if !meta.file_type().is_file() {
        bail!("extracted wmux.exe is not a regular file");
    }
    let len = meta.len();
    if !(MIN_EXE_BYTES..=MAX_EXE_BYTES).contains(&len) {
        bail!("extracted wmux.exe has unexpected size ({len} bytes)");
    }
    let mut header = [0u8; 2];
    {
        use std::io::Read;
        let mut f = std::fs::File::open(exe_path)?;
        f.read_exact(&mut header)?;
    }
    if &header != b"MZ" {
        bail!("extracted wmux.exe does not have a valid Windows PE (MZ) header");
    }
    Ok(())
}

/// Extracts `wmux.exe` from a downloaded release zip using built-in Windows `tar.exe`
/// (with a safe env-var-parameterized PowerShell `Expand-Archive` fallback).
fn extract_wmux_exe_from_zip(zip_path: &Path, extract_dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(extract_dir)?;

    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut extracted_ok = false;
    let system_tar = Path::new(r"C:\Windows\System32\tar.exe");
    if system_tar.is_file() {
        let mut cmd = std::process::Command::new(system_tar);
        cmd.arg("-xf")
            .arg(zip_path)
            .arg("-C")
            .arg(extract_dir)
            .arg("wmux.exe")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(out) = cmd.output()
            && out.status.success()
        {
            extracted_ok = true;
        }
    }

    if !extracted_ok {
        let mut cmd = std::process::Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            "Expand-Archive -LiteralPath $env:WMUX_UPDATE_ZIP -DestinationPath $env:WMUX_UPDATE_OUT -Force",
        ])
        .env("WMUX_UPDATE_ZIP", zip_path)
        .env("WMUX_UPDATE_OUT", extract_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let out = cmd.output().context("failed to run Expand-Archive")?;
        if !out.status.success() {
            bail!(
                "failed to extract update zip: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }

    let exe_path = extract_dir.join("wmux.exe");
    validate_extracted_windows_exe(&exe_path)?;
    Ok(exe_path)
}

/// Atomically swaps `target_exe` (even while currently running on Windows!) with `new_exe_src`:
/// 1. Copies `new_exe_src` to a sibling `.new` file on the same NTFS volume (verifies write access).
/// 2. Removes any stale `.old` file.
/// 3. Renames `target_exe` → `target_exe.old`.
/// 4. Renames `target_exe.new` → `target_exe` (rolling back `.old` → `target_exe` on failure).
/// 5. Cleans up any legacy `wmuxd.exe` sibling.
pub fn replace_exe_atomically(target_exe: &Path, new_exe_src: &Path) -> Result<()> {
    let parent = target_exe
        .parent()
        .ok_or_else(|| anyhow::anyhow!("target exe has no parent directory"))?;
    let file_name = target_exe
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid target exe file name"))?;

    let staged_new = parent.join(format!("{file_name}.new.{}", std::process::id()));
    let backup_old = parent.join(format!("{file_name}.old.{}", std::process::id()));

    std::fs::copy(new_exe_src, &staged_new).with_context(|| {
        format!(
            "无法写入更新文件到目录 {}（请确认当前用户对该目录拥有写权限）",
            parent.display()
        )
    })?;

    if backup_old.exists() {
        let _ = std::fs::remove_file(&backup_old);
    }

    if let Err(err) = std::fs::rename(target_exe, &backup_old) {
        let _ = std::fs::remove_file(&staged_new);
        return Err(err).with_context(|| {
            format!(
                "无法重命名当前程序 {} 进行原地更新",
                target_exe.display()
            )
        });
    }

    if let Err(err) = std::fs::rename(&staged_new, target_exe) {
        // Best-effort rollback so the user is never left without a working wmux.exe
        let _ = std::fs::rename(&backup_old, target_exe);
        let _ = std::fs::remove_file(&staged_new);
        return Err(err).with_context(|| {
            format!(
                "替换新版 {} 失败（已自动回滚至原版本）",
                target_exe.display()
            )
        });
    }

    // Best-effort cleanup of obsolete legacy wmuxd.exe from <= v0.7.0 installations
    let legacy_daemon = parent.join("wmuxd.exe");
    if legacy_daemon.is_file() {
        let _ = std::fs::remove_file(&legacy_daemon);
    }

    Ok(())
}

/// Best-effort cleanup of `wmux.exe.old` and orphaned `wmux.exe.new.*` files on startup.
pub fn cleanup_stale_update_artifacts() {
    let Ok(exe) = resolve_wmux_gui_exe() else {
        return;
    };
    let Some(parent) = exe.parent() else {
        return;
    };
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let lossy = name.to_string_lossy();
            if lossy == "wmux.exe.old"
                || lossy.starts_with("wmux.exe.old.")
                || lossy.starts_with("wmux.exe.new.")
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Downloads, strictly SHA-256 verifies, extracts, and atomically installs the latest release.
/// Returns `Ok(None)` if already up to date.
pub fn perform_self_update(
    current_version: &str,
    known_info: Option<&ReleaseUpdateInfo>,
) -> Result<Option<SelfUpdateReport>> {
    let info = match known_info {
        Some(i) => i.clone(),
        None => match check_latest_github_release(current_version)? {
            Some(i) => i,
            None => return Ok(None),
        },
    };

    let target_exe = resolve_wmux_gui_exe()?;
    let ua = format!("wmux/{current_version}");
    let token = resolve_optional_github_token();
    let (sha_dl_url, zip_dl_url) = if token.is_some() {
        (
            info.sha256_api_url.as_deref().unwrap_or(&info.sha256_url),
            info.zip_api_url.as_deref().unwrap_or(&info.zip_url),
        )
    } else {
        (info.sha256_url.as_str(), info.zip_url.as_str())
    };

    // 1. Download and strictly parse required `.sha256` sidecar (fail-closed!)
    let sha_bytes = winhttp_https_get(
        sha_dl_url,
        &ua,
        "application/octet-stream",
        token.as_deref(),
        MAX_SHA_RESPONSE_BYTES,
        10_000,
    )
    .with_context(|| {
        format!(
            "无法获取 {} 的 SHA-256 校验文件（安全门禁已阻止未校验更新）",
            info.tag_name
        )
    })?;
    let expected_sha = parse_sha256_sidecar(&String::from_utf8_lossy(&sha_bytes))?;

    // 2. Download release zip archive
    let zip_bytes = winhttp_https_get(
        zip_dl_url,
        &ua,
        "application/octet-stream",
        token.as_deref(),
        MAX_ZIP_DOWNLOAD_BYTES,
        60_000,
    )
    .with_context(|| format!("下载 {} 更新包失败", info.tag_name))?;

    // 3. Verify SHA-256 strictly before extracting or touching disk binaries
    let actual_sha = sha256_hex(&zip_bytes);
    if actual_sha != expected_sha {
        bail!(
            "更新包 SHA-256 校验失败！期望 {expected_sha}，实际 {actual_sha}，已中止安装。"
        );
    }

    // 4. Write zip to isolated temp dir, extract & validate PE header, then swap atomically
    let temp_dir = std::env::temp_dir().join(format!(
        "wmux-self-update-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let zip_path = temp_dir.join(format!("wmux-{}-windows-x64.zip", info.tag_name));
    let extract_dir = temp_dir.join("extract");

    let swap_result = (|| -> Result<()> {
        std::fs::create_dir_all(&temp_dir)?;
        std::fs::write(&zip_path, &zip_bytes)?;
        let extracted_exe = extract_wmux_exe_from_zip(&zip_path, &extract_dir)?;
        replace_exe_atomically(&target_exe, &extracted_exe)?;
        Ok(())
    })();

    let _ = std::fs::remove_dir_all(&temp_dir);
    swap_result?;

    Ok(Some(SelfUpdateReport {
        previous_version: current_version.to_string(),
        new_version: info.latest_version,
        tag_name: info.tag_name,
        installed_exe: target_exe,
        sha256_hex: actual_sha,
    }))
}

/// Launches the newly replaced `wmux.exe` GUI window detached so the old process can exit cleanly.
pub fn relaunch_updated_gui(installed_exe: &Path) -> Result<()> {
    let mut cmd = std::process::Command::new(installed_exe);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(DETACHED_PROCESS);
    }
    cmd.spawn()
        .with_context(|| format!("failed to relaunch {}", installed_exe.display()))?;
    Ok(())
}
