use anyhow::{Result, bail};

pub const GITHUB_REPO_OWNER: &str = "nebulahu";
pub const GITHUB_REPO_NAME: &str = "wmux";
pub const LATEST_RELEASE_PAGE_URL: &str = "https://github.com/nebulahu/wmux/releases/latest";

const MAX_UPDATE_RESPONSE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseUpdateInfo {
    pub latest_version: String,
    pub tag_name: String,
    pub html_url: String,
}

/// Parses a SemVer string like `"v0.7.1"` or `"0.7.0"` into `(major, minor, patch)`.
/// Returns `None` for pre-release tags (containing `-`) or malformed versions so stable
/// update prompts never advertise unfinished pre-releases.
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

/// Parses GitHub's `/releases/latest` JSON payload and returns `Some(ReleaseUpdateInfo)`
/// only if a strictly newer stable version is published with a valid GitHub release URL.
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
    let expected_prefix = format!("https://github.com/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases/");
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
    Ok(Some(ReleaseUpdateInfo {
        latest_version: clean_ver,
        tag_name: clean_tag,
        html_url,
    }))
}

/// Performs a lightweight, short-timeout HTTPS GET against GitHub Releases API via native WinHTTP.
#[cfg(windows)]
pub fn check_latest_github_release(current_version: &str) -> Result<Option<ReleaseUpdateInfo>> {
    type HInternet = *mut core::ffi::c_void;
    const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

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

    let agent = wide_null(&format!("wmux/{current_version}"));
    let session = HandleGuard(unsafe {
        WinHttpOpen(
            agent.as_ptr(),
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
        let _ = WinHttpSetTimeouts(session.0, 3_000, 4_000, 4_000, 5_000);
    }

    let host = wide_null("api.github.com");
    let connect = HandleGuard(unsafe { WinHttpConnect(session.0, host.as_ptr(), 443, 0) });
    if connect.0.is_null() {
        bail!("WinHttpConnect failed");
    }

    let verb = wide_null("GET");
    let path = wide_null(&format!(
        "/repos/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases/latest"
    ));
    let request = HandleGuard(unsafe {
        WinHttpOpenRequest(
            connect.0,
            verb.as_ptr(),
            path.as_ptr(),
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    });
    if request.0.is_null() {
        bail!("WinHttpOpenRequest failed");
    }

    let headers = wide_null("Accept: application/vnd.github+json\r\n");
    let sent = unsafe {
        WinHttpSendRequest(
            request.0,
            headers.as_ptr(),
            (headers.len() - 1) as u32,
            core::ptr::null(),
            0,
            0,
            0,
        )
    };
    if sent == 0 {
        bail!("WinHttpSendRequest failed");
    }
    if unsafe { WinHttpReceiveResponse(request.0, core::ptr::null_mut()) } == 0 {
        bail!("WinHttpReceiveResponse failed");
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
        bail!("GitHub API returned HTTP {status_code}");
    }

    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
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
            bail!("WinHttpReadData failed");
        }
        if read_bytes == 0 {
            break;
        }
        if out.len() + (read_bytes as usize) > MAX_UPDATE_RESPONSE_BYTES {
            bail!("GitHub Release response exceeded 64 KiB cap");
        }
        out.extend_from_slice(&chunk[..read_bytes as usize]);
    }

    parse_github_latest_release(current_version, &out)
}

#[cfg(not(windows))]
pub fn check_latest_github_release(_current_version: &str) -> Result<Option<ReleaseUpdateInfo>> {
    Ok(None)
}
