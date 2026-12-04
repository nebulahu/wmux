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

/// Returns the OpenAI Chat Completions `tools` JSON schema array for the 11 workspace tools.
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
                "description": "在 wmux 内置轻量编辑器中为用户打开指定文件并定位到目标行号。",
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
        json!({
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "对已有 UTF-8 文本文件执行精确唯一片段替换（需用户 Diff 审批确认后落盘，自动保留原文件 CRLF/LF 与 BOM）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "目标文件路径"
                        },
                        "old_text": {
                            "type": "string",
                            "description": "文件中待替换的原始文本片段（须在文件内唯一匹配）"
                        },
                        "new_text": {
                            "type": "string",
                            "description": "替换后的新文本内容"
                        }
                    },
                    "required": ["path", "old_text", "new_text"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "创建新 UTF-8 文本文件或完整覆写已有文本文件（需用户 Diff 审批确认后落盘，支持一键撤回）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "目标文件路径"
                        },
                        "content": {
                            "type": "string",
                            "description": "完整的文件文本内容"
                        }
                    },
                    "required": ["path", "content"]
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

/// Transparently wraps a single-line CMD command executed by the AI agent in `Completion` mode
/// so `cmd.exe` emits `OSC 133;D;<ERRORLEVEL>` without enabling `/V:ON` delayed expansion.
/// Skips wrapping constructs (`if`/`for`/`rem`/`::`, line continuation `^`, unbalanced quotes)
/// where appending `& ...` would alter CMD control flow.
pub fn wrap_cmd_completion_command(command: &str) -> String {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.contains(['\r', '\n']) {
        return command.to_string();
    }
    let clean = trimmed.trim_end_matches(|c: char| c == '&' || c.is_whitespace());
    if clean.is_empty() || clean.ends_with('^') {
        return command.to_string();
    }
    let quote_count = clean.bytes().filter(|&b| b == b'"').count();
    if quote_count % 2 != 0 {
        return command.to_string();
    }
    let lower = clean.to_ascii_lowercase();
    if lower.starts_with("if ")
        || lower.starts_with("for ")
        || lower.starts_with("rem ")
        || lower == "rem"
        || lower.starts_with("::")
    {
        return command.to_string();
    }
    format!(
        "{clean} & <nul call set /p =%WMUX_ESC%]133;D;^%ERRORLEVEL^%%WMUX_ESC%\\"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Delete,
    Insert,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedFilePatch {
    pub path: PathBuf,
    pub is_new_file: bool,
    pub summary: String,
    pub diff_lines: Vec<DiffLine>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub original_bytes: Option<Vec<u8>>,
    pub new_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileUndoEntry {
    pub path: PathBuf,
    pub original_bytes: Option<Vec<u8>>,
    pub applied_bytes: Vec<u8>,
    pub label: String,
}

const MAX_EDITABLE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LCS_WINDOW: usize = 450;

/// Evaluates path trust boundaries for `edit_file` / `write_file`.
/// All file writes require explicit user Diff approval; sensitive files or paths outside the
/// workspace root are elevated to `RiskLevel::Destructive` with a clear warning reason.
pub fn check_write_path_access(
    raw_path: &str,
    workspace_root: Option<&Path>,
) -> (PathBuf, RiskLevel, Option<String>) {
    let resolved = resolve_target_path(raw_path, workspace_root);
    if is_sensitive_filename(&resolved) {
        return (
            resolved,
            RiskLevel::Destructive,
            Some("目标文件疑似密钥或凭证文件，请谨慎确认写入内容".to_string()),
        );
    }
    match workspace_root {
        Some(ws_root) if !is_within_workspace(&resolved, ws_root) => (
            resolved,
            RiskLevel::Destructive,
            Some(format!(
                "写入路径位于当前工作区目录（{}）以外",
                ws_root.display()
            )),
        ),
        None => (
            resolved,
            RiskLevel::Destructive,
            Some("当前工作区未绑定根目录，写入本地路径请仔细核对".to_string()),
        ),
        Some(_) => (resolved, RiskLevel::Caution, None),
    }
}

/// Computes compact line-level unified diff hunks (with 3 context lines around edits).
pub fn compute_line_diff(old_text: &str, new_text: &str) -> Vec<DiffLine> {
    let old_norm = old_text.replace("\r\n", "\n");
    let new_norm = new_text.replace("\r\n", "\n");
    fn split_lines(s: &str) -> Vec<&str> {
        if s.is_empty() {
            Vec::new()
        } else {
            s.strip_suffix('\n').unwrap_or(s).split('\n').collect()
        }
    }
    let old_lines: Vec<&str> = split_lines(&old_norm);
    let new_lines: Vec<&str> = split_lines(&new_norm);

    // Strip common prefix and suffix so localized edits in huge files stay O(changed).
    let mut prefix = 0usize;
    let min_len = old_lines.len().min(new_lines.len());
    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (old_lines.len() - prefix)
        && suffix < (new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];

    let mut all_ops: Vec<DiffLine> = Vec::new();
    const CTX: usize = 3;

    // Leading context lines before the first change.
    let lead_start = prefix.saturating_sub(CTX);
    for (idx, line) in old_lines.iter().enumerate().take(prefix).skip(lead_start) {
        all_ops.push(DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(idx + 1),
            new_line: Some(idx + 1),
            text: (*line).to_string(),
        });
    }

    if old_mid.len() <= MAX_LCS_WINDOW && new_mid.len() <= MAX_LCS_WINDOW {
        let m = old_mid.len();
        let n = new_mid.len();
        let stride = n + 1;
        let mut dp = vec![0u32; (m + 1) * stride];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * stride + j] = if old_mid[i] == new_mid[j] {
                    dp[(i + 1) * stride + (j + 1)] + 1
                } else {
                    dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
                };
            }
        }
        let mut i = 0usize;
        let mut j = 0usize;
        while i < m && j < n {
            if old_mid[i] == new_mid[j] {
                all_ops.push(DiffLine {
                    kind: DiffLineKind::Context,
                    old_line: Some(prefix + i + 1),
                    new_line: Some(prefix + j + 1),
                    text: old_mid[i].to_string(),
                });
                i += 1;
                j += 1;
            } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
                all_ops.push(DiffLine {
                    kind: DiffLineKind::Delete,
                    old_line: Some(prefix + i + 1),
                    new_line: None,
                    text: old_mid[i].to_string(),
                });
                i += 1;
            } else {
                all_ops.push(DiffLine {
                    kind: DiffLineKind::Insert,
                    old_line: None,
                    new_line: Some(prefix + j + 1),
                    text: new_mid[j].to_string(),
                });
                j += 1;
            }
        }
        while i < m {
            all_ops.push(DiffLine {
                kind: DiffLineKind::Delete,
                old_line: Some(prefix + i + 1),
                new_line: None,
                text: old_mid[i].to_string(),
            });
            i += 1;
        }
        while j < n {
            all_ops.push(DiffLine {
                kind: DiffLineKind::Insert,
                old_line: None,
                new_line: Some(prefix + j + 1),
                text: new_mid[j].to_string(),
            });
            j += 1;
        }
    } else {
        for (i, line) in old_mid.iter().enumerate() {
            all_ops.push(DiffLine {
                kind: DiffLineKind::Delete,
                old_line: Some(prefix + i + 1),
                new_line: None,
                text: (*line).to_string(),
            });
        }
        for (j, line) in new_mid.iter().enumerate() {
            all_ops.push(DiffLine {
                kind: DiffLineKind::Insert,
                old_line: None,
                new_line: Some(prefix + j + 1),
                text: (*line).to_string(),
            });
        }
    }

    // Trailing context lines after the last change.
    let trail_count = suffix.min(CTX);
    let old_tail_start = old_lines.len() - suffix;
    let new_tail_start = new_lines.len() - suffix;
    for k in 0..trail_count {
        all_ops.push(DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(old_tail_start + k + 1),
            new_line: Some(new_tail_start + k + 1),
            text: old_lines[old_tail_start + k].to_string(),
        });
    }

    // Fold runs of >6 consecutive unchanged context lines between distant hunks so all edit hunks
    // stay visible inside compact approval previews.
    let mut folded = Vec::with_capacity(all_ops.len());
    let mut i = 0;
    while i < all_ops.len() {
        if all_ops[i].kind != DiffLineKind::Context {
            folded.push(all_ops[i].clone());
            i += 1;
            continue;
        }
        let start = i;
        while i < all_ops.len() && all_ops[i].kind == DiffLineKind::Context {
            i += 1;
        }
        let run_len = i - start;
        if run_len > 6 {
            folded.extend_from_slice(&all_ops[start..start + 3]);
            folded.push(DiffLine {
                kind: DiffLineKind::Context,
                old_line: None,
                new_line: None,
                text: format!("··· （折叠 {} 行未变更上下文） ···", run_len - 6),
            });
            folded.extend_from_slice(&all_ops[i - 3..i]);
        } else {
            folded.extend_from_slice(&all_ops[start..i]);
        }
    }
    folded
}

fn read_editable_utf8(path: &Path) -> Result<(Vec<u8>, bool, bool, String), String> {
    let meta = fs::metadata(path).map_err(|e| format!("读取文件元数据失败: {e}"))?;
    if meta.is_dir() {
        return Err(format!("`{}` 是目录而非文件", path.display()));
    }
    if meta.len() > MAX_EDITABLE_FILE_BYTES {
        return Err(format!(
            "文件 `{}` 超过 2 MiB 安全编辑上限（{} B）",
            path.display(),
            meta.len()
        ));
    }
    let raw = fs::read(path).map_err(|e| format!("读取文件 `{}` 失败: {e}", path.display()))?;
    if raw.iter().take(4096).any(|&b| b == 0) {
        return Err(format!("拒绝修改二进制文件 `{}`", path.display()));
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|_| format!("文件 `{}` 不是有效 UTF-8 编码，请手动编辑以避免乱码", path.display()))?;
    let has_bom = text.starts_with('\u{feff}');
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    let use_crlf = stripped.contains("\r\n");
    let normalized = stripped.replace("\r\n", "\n");
    Ok((raw, has_bom, use_crlf, normalized))
}

fn encode_with_style(lf_text: &str, has_bom: bool, use_crlf: bool) -> Vec<u8> {
    let body = if use_crlf {
        lf_text.replace('\n', "\r\n")
    } else {
        lf_text.to_string()
    };
    let mut bytes = Vec::with_capacity(body.len() + if has_bom { 3 } else { 0 });
    if has_bom {
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

pub fn prepare_edit_file(
    path: &Path,
    old_text: &str,
    new_text: &str,
) -> Result<PreparedFilePatch, String> {
    if !path.exists() {
        return Err(format!(
            "文件 `{}` 不存在，新建文件请改用 write_file",
            path.display()
        ));
    }
    if old_text.is_empty() {
        return Err("edit_file 的 old_text 不能为空".to_string());
    }
    let (original_bytes, has_bom, use_crlf, orig_lf) = read_editable_utf8(path)?;
    let old_lf = old_text.replace("\r\n", "\n");
    let new_lf = new_text.replace("\r\n", "\n");

    let match_count = orig_lf.matches(&old_lf).count();
    if match_count == 0 {
        return Err(format!(
            "在 `{}` 中未找到完全匹配的 old_text，请先调用 read_file 核对上下文与缩进",
            path.display()
        ));
    }
    if match_count > 1 {
        return Err(format!(
            "在 `{}` 中找到 {match_count} 处相同的 old_text，请补充更多前后上下文行使其唯一",
            path.display()
        ));
    }

    let updated_lf = orig_lf.replacen(&old_lf, &new_lf, 1);
    let new_bytes = encode_with_style(&updated_lf, has_bom, use_crlf);
    if new_bytes == original_bytes {
        return Err("替换后文件内容无任何变化，无需写入".to_string());
    }
    let diff_lines = compute_line_diff(&orig_lf, &updated_lf);
    let added_lines = diff_lines
        .iter()
        .filter(|l| l.kind == DiffLineKind::Insert)
        .count();
    let removed_lines = diff_lines
        .iter()
        .filter(|l| l.kind == DiffLineKind::Delete)
        .count();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");

    Ok(PreparedFilePatch {
        path: path.to_path_buf(),
        is_new_file: false,
        summary: format!("修改 {file_name} (+{added_lines} / -{removed_lines})"),
        diff_lines,
        added_lines,
        removed_lines,
        original_bytes: Some(original_bytes),
        new_bytes,
    })
}

pub fn prepare_write_file(
    path: &Path,
    content: &str,
    create_only: bool,
) -> Result<PreparedFilePatch, String> {
    let content_lf = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n");
    if path.exists() {
        if create_only {
            return Err(format!("文件 `{}` 已存在", path.display()));
        }
        let (original_bytes, has_bom, use_crlf, orig_lf) = read_editable_utf8(path)?;
        let new_bytes = encode_with_style(&content_lf, has_bom, use_crlf);
        if new_bytes == original_bytes {
            return Err("写入内容与原文件完全一致，无需覆盖".to_string());
        }
        let diff_lines = compute_line_diff(&orig_lf, &content_lf);
        let added_lines = diff_lines
            .iter()
            .filter(|l| l.kind == DiffLineKind::Insert)
            .count();
        let removed_lines = diff_lines
            .iter()
            .filter(|l| l.kind == DiffLineKind::Delete)
            .count();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");
        return Ok(PreparedFilePatch {
            path: path.to_path_buf(),
            is_new_file: false,
            summary: format!("覆写 {file_name} (+{added_lines} / -{removed_lines})"),
            diff_lines,
            added_lines,
            removed_lines,
            original_bytes: Some(original_bytes),
            new_bytes,
        });
    }

    let diff_lines = compute_line_diff("", &content_lf);
    let added_lines = diff_lines
        .iter()
        .filter(|l| l.kind == DiffLineKind::Insert)
        .count();
    let new_bytes = encode_with_style(&content_lf, false, false);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    Ok(PreparedFilePatch {
        path: path.to_path_buf(),
        is_new_file: true,
        summary: format!("新建 {file_name} (+{added_lines} 行)"),
        diff_lines,
        added_lines,
        removed_lines: 0,
        original_bytes: None,
        new_bytes,
    })
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("wmux_file");
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(".{fname}.wmux.{}.{nonce}.tmp", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("写入临时文件失败: {e}"))?;
    if fs::rename(&tmp, path).is_err() {
        let res = fs::write(path, bytes).map_err(|e| format!("写入文件 `{}` 失败: {e}", path.display()));
        let _ = fs::remove_file(&tmp);
        res?;
    }
    Ok(())
}

pub fn apply_prepared_patch(patch: &PreparedFilePatch) -> Result<FileUndoEntry, String> {
    // TOCTOU protection: verify on-disk state matches what was previewed in the Diff card!
    match &patch.original_bytes {
        Some(expected_orig) => {
            let current = fs::read(&patch.path).map_err(|e| {
                format!(
                    "审批期间文件 `{}` 已不可读或被移除，已取消写入: {e}",
                    patch.path.display()
                )
            })?;
            if &current != expected_orig {
                return Err(format!(
                    "审批期间文件 `{}` 已被外部修改，为防覆盖已中止写入，请重新读取后重试",
                    patch.path.display()
                ));
            }
        }
        None => {
            if patch.path.exists() {
                return Err(format!(
                    "审批期间目标新文件 `{}` 已存在，为防覆盖已中止写入",
                    patch.path.display()
                ));
            }
        }
    }

    if let Some(parent) = patch.path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建父目录 `{}` 失败: {e}", parent.display()))?;
    }
    atomic_write_bytes(&patch.path, &patch.new_bytes)?;
    Ok(FileUndoEntry {
        path: patch.path.clone(),
        original_bytes: patch.original_bytes.clone(),
        applied_bytes: patch.new_bytes.clone(),
        label: patch.summary.clone(),
    })
}

pub fn undo_file_patch(entry: &FileUndoEntry) -> Result<String, String> {
    // Verify file still matches what the AI patch wrote so we never clobber subsequent manual edits.
    if let Ok(current) = fs::read(&entry.path)
        && current != entry.applied_bytes
    {
        return Err(format!(
            "文件 `{}` 在 AI 写入后已被再次修改，已拒绝盲目撤回以防覆盖您的改动",
            entry.path.display()
        ));
    }
    match &entry.original_bytes {
        Some(orig) => {
            atomic_write_bytes(&entry.path, orig)?;
            Ok(format!("✓ 已撤回并恢复 `{}`", entry.path.display()))
        }
        None => {
            if entry.path.exists() {
                fs::remove_file(&entry.path)
                    .map_err(|e| format!("删除新建文件 `{}` 失败: {e}", entry.path.display()))?;
            }
            Ok(format!("✓ 已撤回并移除新建文件 `{}`", entry.path.display()))
        }
    }
}
