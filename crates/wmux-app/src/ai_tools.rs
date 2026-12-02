use crate::ai::{RiskLevel, classify_shell_command_risk, truncate_tool_output};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use wmux_protocol::model::{AgentStatus, PaneId, PaneInfo, TerminalScreen};

pub const MAX_TOOL_READ_LINES: usize = 200;
pub const MAX_TOOL_OUTPUT_BYTES: usize = 8 * 1024;
const MAX_READ_FILE_BYTES: u64 = 512 * 1024;
const MAX_SEARCH_FILE_BYTES: u64 = 1024 * 1024;
const MAX_SEARCH_SCANNED_FILES: usize = 2000;
const MAX_SEARCH_MATCHES: usize = 80;
const MAX_DIR_ENTRIES: usize = 150;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".next",
    "dist",
    "build",
    "__pycache__",
    ".venv",
    "venv",
    ".cargo",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathAccess {
    Allowed(PathBuf),
    RequiresApproval {
        resolved_path: PathBuf,
        reason: String,
        risk: RiskLevel,
    },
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
    if let Ok(canon) = fs::canonicalize(path) {
        let s = canon.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
        return canon;
    }

    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

/// Checks whether `file_name` matches common secret/credential filenames that must never be
/// silently auto-read without user consent.
pub fn is_sensitive_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();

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

/// Returns the OpenAI Chat Completions `tools` JSON schema array for the 9 workspace tools.
pub fn builtin_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "list_directory",
                "description": "列出指定目录下的子目录与文件（自动忽略 .git / target / node_modules 等缓存目录）。只读安全操作。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "目录路径（可为相对当前工作区的路径或绝对路径；留空默认当前工作区根目录）"
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "按行区间只读查看文本文件内容（带行号输出，单次最多 200 行）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "要读取的文件路径"
                        },
                        "start_line": {
                            "type": "integer",
                            "description": "起始行号（从 1 开始，默认 1）"
                        },
                        "end_line": {
                            "type": "integer",
                            "description": "结束行号（包含该行，默认 160）"
                        }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_files",
                "description": "在目录树中搜索包含指定文本关键字（不区分大小写）的文件与行号。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": {
                            "type": "string",
                            "description": "要查找的关键字文本"
                        },
                        "path": {
                            "type": "string",
                            "description": "可选限定搜索的子目录或文件路径（默认当前工作区目录）"
                        }
                    },
                    "required": ["pattern"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "git_inspect",
                "description": "只读查询当前工作区的 Git 分支、状态（git status）及近期代码变更摘要（git diff）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "include_diff": {
                            "type": "boolean",
                            "description": "是否附带未提交 diff 内容摘要（默认 true）"
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_panes",
                "description": "列出当前工作区下所有终端分屏（Pane）的 ID、标题、Shell 类型、工作目录与运行状态。",
                "parameters": {
                    "type": "object",
                    "properties": {}
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "capture_pane",
                "description": "截取指定终端分屏最近的屏幕与滚动历史文本输出（用于查看报错栈或服务运行日志）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pane_id": {
                            "type": "string",
                            "description": "目标分屏 ID（可留空默认当前焦点分屏，支持 8 位短 ID 或完整 UUID）"
                        },
                        "lines": {
                            "type": "integer",
                            "description": "截取最近多少行（默认 80，最大 200）"
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "split_pane",
                "description": "基于指定分屏向右（right）或向下（down）新建一个终端分屏，并返回新分屏的 pane_id（适合多服务分屏联调或目标分屏忙碌时新开终端）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pane_id": {
                            "type": "string",
                            "description": "基准分屏 ID（留空默认当前焦点分屏）"
                        },
                        "direction": {
                            "type": "string",
                            "enum": ["right", "down"],
                            "description": "分屏方向：right（向右水平拆分）或 down（向下垂直拆分）"
                        },
                        "cwd": {
                            "type": "string",
                            "description": "可选新分屏初始工作目录"
                        }
                    },
                    "required": ["direction"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "run_command",
                "description": "在指定终端分屏的真实 Shell 中执行命令并捕获输出。注意：若目标分屏正在运行其他进程，请先调用 split_pane 新建空闲分屏；若启动 npm run dev 等不退出的常驻服务，请将 wait_mode 设为 startup。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "适配目标分屏 Shell 语法的可执行命令"
                        },
                        "pane_id": {
                            "type": "string",
                            "description": "目标分屏 ID（留空默认当前焦点分屏）"
                        },
                        "wait_mode": {
                            "type": "string",
                            "enum": ["completion", "startup"],
                            "description": "completion（默认，等待命令退出并返回退出码与输出，最长 30 秒）；startup（用于常驻服务启动，观察约 4 秒后截取启动日志立即返回）"
                        }
                    },
                    "required": ["command"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "open_editor",
                "description": "在 wmux 内置轻量编辑器中为用打开指定文件并定位到目标行号。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "文件路径"
                        },
                        "line": {
                            "type": "integer",
                            "description": "定位行号（从 1 开始，可选）"
                        }
                    },
                    "required": ["path"]
                }
            }
        }),
    ]
}

pub fn execute_list_directory(dir_path: &Path) -> String {
    if !dir_path.exists() {
        return format!("错误：路径不存在 `{}`", dir_path.display());
    }
    if !dir_path.is_dir() {
        return format!("错误：`{}` 是文件而非目录，请改用 read_file", dir_path.display());
    }
    let rd = match fs::read_dir(dir_path) {
        Ok(rd) => rd,
        Err(err) => return format!("读取目录 `{}` 失败: {err}", dir_path.display()),
    };

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut skipped_cache = Vec::new();

    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let ft = entry.file_type().ok();
        let is_dir = ft.as_ref().is_some_and(|t| t.is_dir());
        if is_dir && IGNORED_DIRS.iter().any(|ig| name.eq_ignore_ascii_case(ig)) {
            skipped_cache.push(name);
            continue;
        }
        if is_dir {
            dirs.push(format!("  [DIR]  {name}/"));
        } else {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            files.push(format!("  [FILE] {name} ({size} B)"));
        }
    }

    dirs.sort();
    files.sort();

    let total = dirs.len() + files.len();
    let mut lines = vec![format!("目录 `{}`（共 {total} 项）：", dir_path.display())];
    for item in dirs.into_iter().chain(files).take(MAX_DIR_ENTRIES) {
        lines.push(item);
    }
    if total > MAX_DIR_ENTRIES {
        lines.push(format!("  ... 其余 {} 项已省略", total - MAX_DIR_ENTRIES));
    }
    if !skipped_cache.is_empty() {
        skipped_cache.sort();
        lines.push(format!(
            "（已折叠构建/缓存目录：{}）",
            skipped_cache.join(", ")
        ));
    }
    truncate_tool_output(&lines.join("\n"), MAX_TOOL_READ_LINES, MAX_TOOL_OUTPUT_BYTES)
}

pub fn execute_read_file(file_path: &Path, start_line: Option<usize>, end_line: Option<usize>) -> String {
    if !file_path.exists() {
        return format!("错误：文件不存在 `{}`", file_path.display());
    }
    if file_path.is_dir() {
        return format!("错误：`{}` 是目录，请改用 list_directory", file_path.display());
    }
    let meta = match fs::metadata(file_path) {
        Ok(m) => m,
        Err(err) => return format!("读取文件元数据失败: {err}"),
    };
    let read_cap = meta.len().min(MAX_READ_FILE_BYTES) as usize;
    let mut file = match fs::File::open(file_path) {
        Ok(f) => f,
        Err(err) => return format!("打开文件 `{}` 失败: {err}", file_path.display()),
    };
    let mut buf = Vec::with_capacity(read_cap.min(65536));
    if let Err(err) = (&mut file).take(MAX_READ_FILE_BYTES).read_to_end(&mut buf) {
        return format!("读取文件内容失败: {err}");
    }
    if buf.iter().take(4096).any(|&b| b == 0) {
        return format!("文件 `{}` 为二进制文件（{} B），跳过文本读取。", file_path.display(), meta.len());
    }

    let text = String::from_utf8_lossy(&buf);
    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len();
    if total_lines == 0 {
        return format!("文件 `{}` 为空（0 行）。", file_path.display());
    }

    let start = start_line.unwrap_or(1).max(1);
    if start > total_lines {
        return format!(
            "请求起始行 {start} 超出文件 `{}` 总行数（共 {total_lines} 行）。",
            file_path.display()
        );
    }
    let requested_end = end_line.unwrap_or(start + 159).max(start);
    let end = requested_end
        .min(start + MAX_TOOL_READ_LINES - 1)
        .min(total_lines);

    let mut out = Vec::with_capacity(end - start + 3);
    out.push(format!(
        "文件 `{}`（显示第 {start}-{end} 行，共 {total_lines} 行{}）：",
        file_path.display(),
        if meta.len() > MAX_READ_FILE_BYTES {
            "，大文件已截断至前 512 KiB"
        } else {
            ""
        }
    ));
    for (idx, line) in all_lines[start - 1..end].iter().enumerate() {
        let line_no = start + idx;
        let clipped: String = if line.chars().count() > 300 {
            let prefix: String = line.chars().take(300).collect();
            format!("{prefix} ...[行超长截断]")
        } else {
            (*line).to_string()
        };
        out.push(format!("{line_no:>4} | {clipped}"));
    }
    truncate_tool_output(&out.join("\n"), MAX_TOOL_READ_LINES + 5, MAX_TOOL_OUTPUT_BYTES)
}

pub fn execute_search_files(root: &Path, pattern: &str) -> String {
    let needle = pattern.trim();
    if needle.is_empty() {
        return "错误：搜索关键字 pattern 不能为空".to_string();
    }
    if !root.exists() {
        return format!("错误：搜索路径不存在 `{}`", root.display());
    }

    let needle_lower = needle.to_ascii_lowercase();
    let mut matches = Vec::new();
    let mut scanned_files = 0usize;

    let base_dir = if root.is_file() {
        root.parent().unwrap_or(root)
    } else {
        root
    };
    search_walk(
        root,
        base_dir,
        &needle_lower,
        &mut scanned_files,
        &mut matches,
    );

    if matches.is_empty() {
        return format!(
            "在 `{}` 下检索了 {scanned_files} 个文件，未找到包含 `{needle}` 的匹配行。",
            root.display()
        );
    }

    let hit_cap = matches.len() >= MAX_SEARCH_MATCHES;
    let mut out = vec![format!(
        "在 `{}` 中找到 {} 处匹配 `{needle}`{}：",
        root.display(),
        matches.len(),
        if hit_cap { "（已达单次显示上限）" } else { "" }
    )];
    out.extend(matches);
    truncate_tool_output(&out.join("\n"), MAX_TOOL_READ_LINES, MAX_TOOL_OUTPUT_BYTES)
}

fn search_walk(
    current: &Path,
    base_dir: &Path,
    needle_lower: &str,
    scanned_files: &mut usize,
    matches: &mut Vec<String>,
) {
    if *scanned_files >= MAX_SEARCH_SCANNED_FILES || matches.len() >= MAX_SEARCH_MATCHES {
        return;
    }

    if current.is_file() {
        if is_sensitive_filename(current) {
            return;
        }
        let Ok(meta) = fs::metadata(current) else {
            return;
        };
        if meta.len() == 0 || meta.len() > MAX_SEARCH_FILE_BYTES {
            return;
        }
        let Ok(bytes) = fs::read(current) else {
            return;
        };
        if bytes.iter().take(2048).any(|&b| b == 0) {
            return;
        }
        *scanned_files += 1;
        let content = String::from_utf8_lossy(&bytes);
        let rel = current
            .strip_prefix(base_dir)
            .unwrap_or(current)
            .to_string_lossy();
        for (idx, line) in content.lines().enumerate() {
            if line.to_ascii_lowercase().contains(needle_lower) {
                let preview: String = line.trim().chars().take(180).collect();
                matches.push(format!("{rel}:{}: {preview}", idx + 1));
                if matches.len() >= MAX_SEARCH_MATCHES {
                    return;
                }
            }
        }
        return;
    }

    let Ok(rd) = fs::read_dir(current) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        if *scanned_files >= MAX_SEARCH_SCANNED_FILES || matches.len() >= MAX_SEARCH_MATCHES {
            break;
        }
        if path.is_dir() {
            let dir_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if IGNORED_DIRS
                .iter()
                .any(|ig| dir_name.eq_ignore_ascii_case(ig))
            {
                continue;
            }
        }
        search_walk(&path, base_dir, needle_lower, scanned_files, matches);
    }
}

pub fn execute_git_inspect(cwd: &Path, include_diff: bool) -> String {
    if !cwd.exists() {
        return format!("错误：目录不存在 `{}`", cwd.display());
    }

    let run_git = |args: &[&str]| -> Result<String> {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(cwd);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let out = cmd.output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("{}", stderr.trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };

    let status = match run_git(&["status", "--short", "--branch"]) {
        Ok(s) => s,
        Err(err) => return format!("当前目录不是 Git 仓库或 git 调用失败: {err}"),
    };

    let mut sections = vec![format!("=== git status ({}) ===\n{}", cwd.display(), status.trim())];
    if include_diff {
        if let Ok(stat) = run_git(&["diff", "HEAD", "--stat"])
            && !stat.trim().is_empty()
        {
            sections.push(format!("=== git diff HEAD --stat ===\n{}", stat.trim()));
        }
        if let Ok(diff) = run_git(&["diff", "HEAD"])
            && !diff.trim().is_empty()
        {
            sections.push(format!("=== git diff HEAD ===\n{}", diff.trim()));
        }
    }

    truncate_tool_output(
        &sections.join("\n\n"),
        MAX_TOOL_READ_LINES,
        MAX_TOOL_OUTPUT_BYTES,
    )
}

pub fn format_panes_list(panes: &[PaneInfo], active_pane: Option<PaneId>) -> String {
    if panes.is_empty() {
        return "当前工作区暂无终端分屏。".to_string();
    }
    let mut lines = vec![format!("当前工作区分屏列表（共 {} 个）：", panes.len())];
    for p in panes {
        let marker = if Some(p.id) == active_pane {
            "* [当前焦点]"
        } else {
            "  "
        };
        let cwd = p.cwd.as_deref().unwrap_or("(未知)");
        lines.push(format!(
            "{marker} pane_id={} (短ID: {}) | 标题: {} | Shell: {} | 状态: {:?} | 目录: {}",
            p.id,
            p.id.short(),
            p.title,
            p.shell.name,
            p.agent_status,
            cwd
        ));
    }
    lines.join("\n")
}

/// Evaluates risk level of a `run_command` tool call for auto-run vs user confirmation.
pub fn evaluate_run_command_risk(command: &str, wait_mode: &str) -> RiskLevel {
    if wait_mode.eq_ignore_ascii_case("startup") {
        // Long-running server startup binds ports / spawns persistent background processes -> require confirmation unless destructive.
        let base = classify_shell_command_risk(command);
        return if base == RiskLevel::Destructive {
            RiskLevel::Destructive
        } else {
            RiskLevel::Caution
        };
    }
    classify_shell_command_risk(command)
}
