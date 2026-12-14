//! Workspace CWD resolution, path normalization/containment, sensitive-file guards,
//! and terminal pane busy-state inspection.

use crate::ai::RiskLevel;
use anyhow::{Result, bail};
use std::fs;
use std::path::{Component, Path, PathBuf};
use wmux_protocol::model::{AgentStatus, PaneId, PaneInfo, TerminalScreen};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathAccess {
    Allowed(PathBuf),
    RequiresApproval {
        resolved_path: PathBuf,
        reason: String,
        risk: RiskLevel,
    },
}

/// Sanitizes a raw CWD string coming from PTY OSC 7 / PowerShell / blocks / workspace metadata.
///
/// Handles:
/// - surrounding whitespace & quotes
/// - PowerShell provider prefixes (`Microsoft.PowerShell.Core\FileSystem::` / `FileSystem::`)
/// - Windows verbatim prefix (`\\?\`)
/// - `file://` URIs (including percent-encoded spaces and UTF-8/CJK paths)
/// - leading slash before a Windows drive letter (`/E:/foo` -> `E:\foo`)
pub fn sanitize_cwd_string(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s = s[1..s.len() - 1].trim();
    }
    if s.is_empty() {
        return None;
    }

    // Strip PowerShell FileSystem provider prefix (case-insensitive).
    for prefix in [
        "Microsoft.PowerShell.Core\\FileSystem::",
        "FileSystem::",
    ] {
        if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
            s = s[prefix.len()..].trim();
            break;
        }
    }

    // Decode `file://` URIs if any slipped through without daemon decoding.
    let owned: String = if s.len() >= 7 && s[..7].eq_ignore_ascii_case("file://") {
        let after = &s[7..];
        let body = if let Some(rest) = after.strip_prefix('/') {
            // `file:///E:/...` or `file:///home/...`
            if is_windows_drive_prefix(rest) {
                rest.to_string()
            } else {
                format!("/{rest}")
            }
        } else if let Some((host, path)) = after.split_once('/') {
            if host.eq_ignore_ascii_case("localhost") || host.is_empty() {
                if is_windows_drive_prefix(path) {
                    path.to_string()
                } else {
                    format!("/{path}")
                }
            } else {
                format!(r"\\{host}\{path}")
            }
        } else {
            after.to_string()
        };
        percent_decode_utf8(&body)
    } else {
        s.to_string()
    };

    let mut clean = owned.trim().to_string();
    if let Some(stripped) = clean.strip_prefix(r"\\?\") {
        clean = stripped.to_string();
    }
    // Strip leading `/` before a Windows drive letter (e.g. `/E:/repo` -> `E:\repo`).
    if let Some(rest) = clean.strip_prefix('/')
        && is_windows_drive_prefix(rest)
    {
        clean = rest.to_string();
    }
    if is_windows_drive_prefix(&clean) {
        clean = clean.replace('/', "\\");
    }

    let trimmed = clean.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(super) fn is_windows_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'\\' || b[2] == b'/')
}

fn percent_decode_utf8(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Converts a Git Bash / MSYS2 path like `/e/AiTool/Tmux` or `/c` into a Windows path (`E:\AiTool\Tmux`).
pub fn msys_path_to_windows(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    if bytes.len() >= 2
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && (bytes.len() == 2 || bytes[2] == b'/')
    {
        let drive = (bytes[1] as char).to_ascii_uppercase();
        if bytes.len() == 2 {
            return Some(format!("{drive}:\\"));
        }
        let rest = path[3..].replace('/', "\\");
        return Some(format!("{drive}:\\{rest}"));
    }
    None
}

/// Resolves the freshest effective working directory for an AI agent operation.
///
/// Precedence chain:
/// 1. Active/target pane `cwd`
/// 2. Active running block `cwd`
/// 3. Latest completed block `cwd`
/// 4. Workspace `cwd`
pub fn resolve_effective_cwd(
    pane_cwd: Option<&str>,
    active_block_cwd: Option<&str>,
    latest_block_cwd: Option<&str>,
    workspace_cwd: Option<&str>,
) -> Option<PathBuf> {
    for raw in [pane_cwd, active_block_cwd, latest_block_cwd, workspace_cwd]
        .into_iter()
        .flatten()
    {
        if let Some(clean) = sanitize_cwd_string(raw) {
            return Some(PathBuf::from(clean));
        }
    }
    None
}

/// Last-resort fallback: extracts an existing Windows directory from the cursor prompt line of a
/// live `TerminalScreen` (e.g. `PS E:\repo> ` or `C:\repo>`) when daemon CWD metadata is missing.
pub fn extract_prompt_cwd_from_screen(screen: &TerminalScreen) -> Option<String> {
    if screen.alt_screen || screen.rows_data.is_empty() {
        return None;
    }
    let cursor_row = (screen.cursor.row as usize).min(screen.rows_data.len().saturating_sub(1));
    let mut rows_to_check = vec![cursor_row];
    if cursor_row > 0 {
        rows_to_check.push(cursor_row - 1);
    }
    for r in rows_to_check {
        let mut line = String::new();
        for cell in &screen.rows_data[r] {
            if !cell.flags.wide_spacer {
                line.push(cell.ch);
            }
        }
        let trimmed = line.trim_start();
        let without_ps = trimmed.strip_prefix("PS ").unwrap_or(trimmed);
        let Some(gt_idx) = without_ps.find('>') else {
            continue;
        };
        // Only accept genuine idle prompt lines (no non-whitespace command output after `>`).
        if !without_ps[gt_idx + 1..].trim().is_empty() {
            continue;
        }
        let candidate = without_ps[..gt_idx].trim();
        if let Some(clean) = sanitize_cwd_string(candidate)
            && is_windows_drive_prefix(&clean)
            && Path::new(&clean).is_dir()
        {
            return Some(clean);
        }
    }
    None
}

/// Normalizes lexical `.` and `..` components without failing when a path does not yet exist,
/// while resolving existing paths through `dunce`-free canonical comparison where possible.
pub fn resolve_target_path(raw_path: &str, base_cwd: Option<&Path>) -> PathBuf {
    let expanded = expand_tilde(raw_path.trim());
    let candidate = Path::new(&expanded);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else if let Some(base) = base_cwd {
        base.join(candidate)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(candidate)
    };
    normalize_path(&joined)
}

fn expand_tilde(raw: &str) -> String {
    if (raw == "~" || raw.starts_with("~/") || raw.starts_with("~\\"))
        && let Some(home) = dirs::home_dir()
    {
        if raw == "~" {
            return home.to_string_lossy().into_owned();
        }
        return home.join(&raw[2..]).to_string_lossy().into_owned();
    }
    raw.to_string()
}

pub fn normalize_path(path: &Path) -> PathBuf {
    let strip_verbatim = |p: PathBuf| -> PathBuf {
        let s = p.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            PathBuf::from(stripped)
        } else {
            p
        }
    };

    if let Ok(canon) = fs::canonicalize(path) {
        return strip_verbatim(canon);
    }

    // Walk up to the nearest existing ancestor and canonicalize it so symlinks/junctions
    // in parent directories cannot bypass workspace boundaries for newly created files.
    let mut lexical = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => lexical.push(p.as_os_str()),
            Component::RootDir => lexical.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                lexical.pop();
            }
            Component::Normal(seg) => lexical.push(seg),
        }
    }

    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = lexical.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut resolved = strip_verbatim(canon_parent);
            for seg in tail.into_iter().rev() {
                resolved.push(seg);
            }
            return resolved;
        }
        cur = parent;
    }

    lexical
}

/// Checks whether `file_name` matches common secret/credential filenames that must never be
/// silently auto-read without user consent. Strips Windows NTFS ADS suffixes (`:stream`) and
/// trailing dots/spaces that Windows `CreateFileW` normalizes away.
pub fn is_sensitive_filename(path: &Path) -> bool {
    let Some(raw_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let without_ads = raw_name.split(':').next().unwrap_or(raw_name);
    let trimmed = without_ads.trim_end_matches([' ', '.']);
    let lower = trimmed.to_ascii_lowercase();

    if matches!(
        lower.as_str(),
        ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
    ) {
        return false;
    }
    if lower == ".env" || lower.starts_with(".env.") {
        return true;
    }
    if lower.contains("id_rsa")
        || lower.contains("id_ed25519")
        || lower.contains("id_ecdsa")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
        || lower.ends_with(".pfx")
        || lower.ends_with(".p12")
        || matches!(
            lower.as_str(),
            "credentials.json" | ".npmrc" | ".pypirc" | ".netrc" | "secrets.toml" | "secrets.yaml"
        )
    {
        return true;
    }
    false
}

pub fn is_within_workspace(target: &Path, workspace_root: &Path) -> bool {
    let norm_target = normalize_path(target);
    let norm_root = normalize_path(workspace_root);

    if cfg!(windows) {
        let t_comps: Vec<String> = norm_target
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        let r_comps: Vec<String> = norm_root
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        if r_comps.is_empty() || t_comps.len() < r_comps.len() {
            return false;
        }
        t_comps[..r_comps.len()] == r_comps[..]
    } else {
        norm_target.starts_with(&norm_root)
    }
}

/// Validates path trust boundaries for local read-only tools:
/// 1. Outside current workspace root -> requires explicit user approval.
/// 2. Sensitive credential/key file -> requires explicit user approval.
pub fn check_read_path_access(
    raw_path: &str,
    workspace_root: Option<&Path>,
    check_sensitive_file: bool,
) -> PathAccess {
    let resolved = resolve_target_path(raw_path, workspace_root);

    if check_sensitive_file && is_sensitive_filename(&resolved) {
        return PathAccess::RequiresApproval {
            resolved_path: resolved,
            reason: "目标文件可能包含密钥或凭证，需确认后读取".to_string(),
            risk: RiskLevel::Caution,
        };
    }

    let Some(ws_root) = workspace_root else {
        return PathAccess::RequiresApproval {
            resolved_path: resolved,
            reason: "当前工作区未绑定根目录，读取本地路径需确认".to_string(),
            risk: RiskLevel::Caution,
        };
    };

    if !is_within_workspace(&resolved, ws_root) {
        return PathAccess::RequiresApproval {
            resolved_path: resolved,
            reason: format!("路径位于当前工作区目录（{}）以外", ws_root.display()),
            risk: RiskLevel::Caution,
        };
    }

    PathAccess::Allowed(resolved)
}

/// Resolves a `pane_id` string (full UUID or unique prefix such as 8-char short ID) within a workspace.
pub fn resolve_pane_in_workspace(
    raw_id: Option<&str>,
    default_pane: Option<PaneId>,
    workspace_panes: &[PaneInfo],
) -> Result<PaneId> {
    let Some(trimmed) = raw_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return default_pane
            .or_else(|| workspace_panes.first().map(|p| p.id))
            .ok_or_else(|| anyhow::anyhow!("当前工作区没有可用终端分屏"));
    };

    if let Ok(exact) = PaneId::parse(trimmed)
        && workspace_panes.iter().any(|p| p.id == exact)
    {
        return Ok(exact);
    }

    let lower = trimmed.to_ascii_lowercase();
    let matches: Vec<PaneId> = workspace_panes
        .iter()
        .filter(|p| p.id.to_string().to_ascii_lowercase().starts_with(&lower))
        .map(|p| p.id)
        .collect();

    match matches.as_slice() {
        [single] => Ok(*single),
        [] => bail!("未找到匹配的分屏 ID `{trimmed}`，请先调用 list_panes 查看有效分屏"),
        _ => bail!("分屏 ID 前缀 `{trimmed}` 匹配到多个分屏，请提供更完整的 pane_id"),
    }
}

/// Checks whether a target pane is currently busy executing a foreground program so `run_command`
/// will not blindly inject keystrokes into a running server or interactive TUI.
pub fn detect_pane_busy_reason(
    pane: &PaneInfo,
    screen: Option<&TerminalScreen>,
    agent_busy_triggered: bool,
) -> Option<String> {
    if agent_busy_triggered {
        return Some(format!(
            "分屏 {} ({}) 正在运行尚未退出的后台/常驻命令",
            pane.id.short(),
            pane.title
        ));
    }
    if pane.agent_status == AgentStatus::Running {
        return Some(format!(
            "分屏 {} ({}) 当前处于 Running 执行状态",
            pane.id.short(),
            pane.title
        ));
    }

    if let Some(scr) = screen
        && !scr.rows_data.is_empty()
    {
        let cur_row = (scr.cursor.row as usize).min(scr.rows_data.len() - 1);
        let row_text = row_to_trimmed(&scr.rows_data[cur_row]);
        let prev_text = if cur_row > 0 {
            row_to_trimmed(&scr.rows_data[cur_row - 1])
        } else {
            String::new()
        };

        // If the terminal has non-empty output above an empty cursor line and neither line looks like
        // a shell prompt, a foreground program (e.g. `npm run dev` / `python server.py`) is holding stdin.
        let any_prior_output = (0..cur_row).any(|r| !row_to_trimmed(&scr.rows_data[r]).is_empty());
        if row_text.is_empty()
            && any_prior_output
            && !looks_like_shell_prompt(&prev_text)
        {
            return Some(format!(
                "分屏 {} ({}) 疑似有前台进程正在占用终端（末尾行：`{}`）",
                pane.id.short(),
                pane.title,
                prev_text.chars().take(48).collect::<String>()
            ));
        }
    }

    None
}

fn row_to_trimmed(row: &[wmux_protocol::model::TerminalCell]) -> String {
    let mut s = String::with_capacity(row.len());
    for cell in row {
        if cell.flags.wide_spacer {
            continue;
        }
        s.push(if cell.ch == '\0' { ' ' } else { cell.ch });
    }
    s.trim().to_string()
}

fn looks_like_shell_prompt(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let prompt_endings = ['>', '$', '#', '%', '❯', '➜', 'λ', '›'];
    if prompt_endings.iter().any(|ch| trimmed.ends_with(*ch)) {
        return true;
    }
    trimmed.starts_with("PS ")
}
