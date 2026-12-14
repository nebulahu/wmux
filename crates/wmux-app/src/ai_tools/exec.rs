//! Local read-only FS/git executors, headless direct shell execution,
//! and terminal pane/block formatting helpers.

use crate::ai::{RiskLevel, classify_shell_command_risk, truncate_tool_output};
use crate::ai_tools::path_policy::{
    is_sensitive_filename, is_windows_drive_prefix, msys_path_to_windows, sanitize_cwd_string,
};
use crate::ai_tools::{
    IGNORED_DIRS, MAX_DIR_ENTRIES, MAX_READ_FILE_BYTES, MAX_SEARCH_FILE_BYTES, MAX_SEARCH_MATCHES,
    MAX_SEARCH_SCANNED_FILES, MAX_TOOL_OUTPUT_BYTES, MAX_TOOL_READ_LINES,
};
use anyhow::{Result, bail};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};
use wmux_protocol::model::{
    BlockState, CommandBlock, CommandBlockSummary, PaneId, PaneInfo, ShellProfile,
};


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

fn resolve_git_dir_for_inspect(cwd: &Path) -> Option<PathBuf> {
    let mut cur = Some(cwd);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file()
            && let Ok(content) = fs::read_to_string(&dot_git)
            && let Some(raw) = content
                .lines()
                .next()
                .and_then(|l| l.trim().strip_prefix("gitdir:"))
        {
            let target = PathBuf::from(raw.trim());
            let resolved = if target.is_absolute() {
                target
            } else {
                dir.join(target)
            };
            if resolved.is_dir() {
                return Some(resolved);
            }
        }
        cur = dir.parent();
    }
    None
}

fn scan_git_lock_files(git_dir: &Path) -> Vec<(PathBuf, u64, Option<u64>)> {
    let mut locks = Vec::new();
    let now = SystemTime::now();

    fn collect_locks(
        dir: &Path,
        depth: usize,
        now: SystemTime,
        out: &mut Vec<(PathBuf, u64, Option<u64>)>,
    ) {
        if depth > 4 || out.len() >= 20 {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Ok(ft) = entry.file_type() {
                if ft.is_file() && name.ends_with(".lock") {
                    let meta = entry.metadata().ok();
                    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                    let age = meta
                        .and_then(|m| m.modified().ok())
                        .and_then(|m| now.duration_since(m).ok())
                        .map(|d| d.as_secs());
                    out.push((path, size, age));
                } else if ft.is_dir() && (depth > 0 || name == "refs" || name == "worktrees") {
                    collect_locks(&path, depth + 1, now, out);
                }
            }
        }
    }

    collect_locks(git_dir, 0, now, &mut locks);
    locks.sort_by(|a, b| a.0.cmp(&b.0));
    locks
}

fn detect_ongoing_git_operations(git_dir: &Path) -> Vec<&'static str> {
    let markers: &[(&str, &str)] = &[
        ("MERGE_HEAD", "MERGE（合并进行中）"),
        ("REBASE_HEAD", "REBASE（变基进行中）"),
        ("rebase-merge", "REBASE-MERGE（交互式变基进行中）"),
        ("rebase-apply", "REBASE-APPLY（补丁/变基应用中）"),
        ("CHERRY_PICK_HEAD", "CHERRY-PICK（拣选进行中）"),
        ("REVERT_HEAD", "REVERT（回滚进行中）"),
        ("BISECT_LOG", "BISECT（二分排查进行中）"),
    ];
    markers
        .iter()
        .filter(|(rel, _)| git_dir.join(rel).exists())
        .map(|(_, label)| *label)
        .collect()
}

fn list_active_git_processes() -> Option<Vec<String>> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq git.exe", "/FO", "CSV", "/NH"])
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut procs = Vec::new();
        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('"')
                && trimmed.to_ascii_lowercase().contains("git.exe")
            {
                procs.push(trimmed.to_string());
            }
        }
        Some(procs)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub fn execute_git_inspect(cwd: &Path, include_diff: bool) -> String {
    if !cwd.exists() {
        return format!("错误：目录不存在 `{}`", cwd.display());
    }

    let git_dir = resolve_git_dir_for_inspect(cwd);
    let mut sections: Vec<String> = Vec::new();

    if let Some(ref gd) = git_dir {
        let locks = scan_git_lock_files(gd);
        let ongoing = detect_ongoing_git_operations(gd);
        if !locks.is_empty() || !ongoing.is_empty() {
            let mut diag = vec![format!("=== Git 锁与状态诊断 (git_dir: {}) ===", gd.display())];
            if !locks.is_empty() {
                diag.push("检测到以下 Git 锁文件：".to_string());
                for (path, size, age) in &locks {
                    let age_str = age
                        .map(|s| format!("{s}s 前修改"))
                        .unwrap_or_else(|| "修改时间未知".to_string());
                    diag.push(format!("  - `{}` ({size} B, {age_str})", path.display()));
                }
                match list_active_git_processes() {
                    Some(procs) if !procs.is_empty() => {
                        diag.push(format!(
                            "当前活跃 git.exe 进程（共 {} 个，建议等待完成或确认后再操作）：",
                            procs.len()
                        ));
                        for p in procs.into_iter().take(6) {
                            diag.push(format!("  - {p}"));
                        }
                    }
                    Some(_) => {
                        let first_lock = locks
                            .first()
                            .map(|(p, _, _)| p.display().to_string())
                            .unwrap_or_default();
                        diag.push(format!(
                            "当前未检测到正在运行的 git.exe 进程：上述锁文件极大概率是异常中断残留的陈旧锁（stale lock）。恢复建议：用 `run_command` 删除该锁文件（PowerShell: `Remove-Item -Force '{first_lock}'`），再用 `git --no-optional-locks status` 验证恢复。"
                        ));
                    }
                    None => {}
                }
            }
            if !ongoing.is_empty() {
                diag.push(format!("正在进行的 Git 操作：{}", ongoing.join("、")));
            }
            sections.push(diag.join("\n"));
        }
    }

    let run_git = |args: &[&str]| -> Result<String> {
        let mut cmd = Command::new("git");
        cmd.arg("--no-optional-locks")
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_PAGER", "cat")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .current_dir(cwd);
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

    match run_git(&["status", "--short", "--branch"]) {
        Ok(status) => {
            sections.push(format!(
                "=== git status ({}) ===\n{}",
                cwd.display(),
                status.trim()
            ));
        }
        Err(err) => {
            if sections.is_empty() {
                return format!("当前目录不是 Git 仓库或 git 调用失败: {err}");
            }
            sections.push(format!("=== git status 失败 ===\n{err}"));
        }
    }

    if let Ok(wt_raw) = run_git(&["worktree", "list", "--porcelain"]) {
        let worktrees: Vec<&str> = wt_raw
            .split("\n\n")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if worktrees.len() > 1 {
            let mut wt_lines = vec![format!("=== git worktree list (共 {} 个) ===", worktrees.len())];
            for block in worktrees.into_iter().take(12) {
                let mut path = "";
                let mut branch = "(detached)";
                for line in block.lines() {
                    if let Some(p) = line.strip_prefix("worktree ") {
                        path = p.trim();
                    } else if let Some(b) = line.strip_prefix("branch ") {
                        branch = b.trim().strip_prefix("refs/heads/").unwrap_or(b.trim());
                    }
                }
                if !path.is_empty() {
                    wt_lines.push(format!("  - {path}  [{branch}]"));
                }
            }
            sections.push(wt_lines.join("\n"));
        }
    }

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

#[derive(Debug, Clone)]
pub struct DirectCommandResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub cancelled: bool,
    pub spawn_error: Option<String>,
    pub executed_cwd: Option<String>,
}

/// Pure, testable execution plan produced by [`plan_direct_shell_command`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectCommandPlan {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub host_cwd: Option<PathBuf>,
    pub executed_cwd: Option<String>,
}

const MAX_DIRECT_STREAM_BYTES: usize = 128 * 1024;

fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let pid = child.id().to_string();
        let _ = Command::new("taskkill")
            .args(["/PID", &pid, "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs a non-interactive shell command directly in a headless child process with `CREATE_NO_WINDOW`,
/// piped stdout/stderr, exact OS exit code, and hard timeout/cancellation so the AI agent is never
/// blocked by interactive pagers (`less`), stale prompts, or missing OSC 133 hooks.
pub fn execute_direct_shell_command(
    command: &str,
    cwd: Option<&Path>,
    shell: Option<&ShellProfile>,
    timeout_ms: u64,
    cancel: Option<&AtomicBool>,
) -> DirectCommandResult {
    let plan = match plan_direct_shell_command(command, cwd, shell) {
        Ok(p) => p,
        Err(err) => {
            return DirectCommandResult {
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
                cancelled: false,
                spawn_error: Some(err),
                executed_cwd: cwd.map(|p| p.to_string_lossy().into_owned()),
            };
        }
    };

    let mut cmd = Command::new(&plan.program);
    cmd.args(&plan.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0");
    for (k, v) in &plan.env {
        cmd.env(k, v);
    }
    if let Some(dir) = &plan.host_cwd {
        cmd.current_dir(dir);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return DirectCommandResult {
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
                cancelled: false,
                spawn_error: Some(format!("启动子进程执行命令失败: {err}")),
                executed_cwd: plan.executed_cwd,
            };
        }
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let spawn_reader = |pipe: Option<std::process::ChildStdout>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(p) = pipe {
                let _ = p.take(MAX_DIRECT_STREAM_BYTES as u64).read_to_end(&mut buf);
            }
            buf
        })
    };
    let spawn_err_reader = |pipe: Option<std::process::ChildStderr>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(p) = pipe {
                let _ = p.take(MAX_DIRECT_STREAM_BYTES as u64).read_to_end(&mut buf);
            }
            buf
        })
    };

    let out_handle = spawn_reader(stdout_pipe);
    let err_handle = spawn_err_reader(stderr_pipe);

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(500));
    let mut timed_out = false;
    let mut cancelled = false;
    let mut exit_code: Option<i32> = None;

    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            cancelled = true;
            kill_process_tree(&mut child);
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code();
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_process_tree(&mut child);
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(_) => {
                kill_process_tree(&mut child);
                break;
            }
        }
    }

    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();

    DirectCommandResult {
        exit_code,
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        timed_out,
        cancelled,
        spawn_error: None,
        executed_cwd: plan.executed_cwd,
    }
}

fn posix_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// Builds a shell-specific execution plan that guarantees the command runs in the exact target
/// working directory across PowerShell, CMD, Git Bash (`CHERE_INVOKING=1`), and WSL (`--cd` / POSIX `cd`).
///
/// Never silently falls back to `wmux.exe`'s launch/dist directory when `cwd` is missing or invalid.
pub fn plan_direct_shell_command(
    command: &str,
    cwd: Option<&Path>,
    shell: Option<&ShellProfile>,
) -> std::result::Result<DirectCommandPlan, String> {
    let shell_id = shell.map(|s| s.id.as_str()).unwrap_or("");
    let prog = shell
        .map(|s| s.program.as_str())
        .filter(|p| !p.trim().is_empty());
    let sanitized_cwd = cwd.and_then(|p| sanitize_cwd_string(&p.to_string_lossy()));

    if shell_id.starts_with("wsl") {
        let mut args: Vec<String> = shell.map(|s| s.args.clone()).unwrap_or_default();
        if let Some(ref dir_str) = sanitized_cwd {
            if dir_str.starts_with('/') && !is_windows_drive_prefix(&dir_str[1..]) {
                // Linux path inside WSL: `cd --` inside `sh -lc` works on every WSL version.
                let wrapped = format!("cd -- {} && {command}", posix_single_quote(dir_str));
                args.extend(["--".to_string(), "sh".to_string(), "-lc".to_string(), wrapped]);
                return Ok(DirectCommandPlan {
                    program: prog.unwrap_or("wsl.exe").to_string(),
                    args,
                    env: Vec::new(),
                    host_cwd: None,
                    executed_cwd: Some(dir_str.clone()),
                });
            }
            let win_path = PathBuf::from(dir_str);
            if !win_path.is_dir() {
                return Err(format!(
                    "错误：目标执行目录不存在或不可访问：`{dir_str}`，已中止执行（避免回退到程序安装目录）。"
                ));
            }
            args.extend([
                "--cd".to_string(),
                dir_str.clone(),
                "--".to_string(),
                "sh".to_string(),
                "-c".to_string(),
                command.to_string(),
            ]);
            return Ok(DirectCommandPlan {
                program: prog.unwrap_or("wsl.exe").to_string(),
                args,
                env: Vec::new(),
                host_cwd: Some(win_path),
                executed_cwd: Some(dir_str.clone()),
            });
        }
        // Unknown CWD in WSL: start at `~` rather than inheriting wmux.exe's launch directory.
        args.extend([
            "--cd".to_string(),
            "~".to_string(),
            "--".to_string(),
            "sh".to_string(),
            "-lc".to_string(),
            command.to_string(),
        ]);
        return Ok(DirectCommandPlan {
            program: prog.unwrap_or("wsl.exe").to_string(),
            args,
            env: Vec::new(),
            host_cwd: None,
            executed_cwd: Some("~".to_string()),
        });
    }

    // Resolve host directory for PowerShell / CMD / Git Bash.
    let host_cwd = if let Some(ref dir_str) = sanitized_cwd {
        let converted = if shell_id == "git-bash" {
            msys_path_to_windows(dir_str).unwrap_or_else(|| dir_str.clone())
        } else {
            dir_str.clone()
        };
        let candidate = PathBuf::from(&converted);
        if !candidate.is_dir() {
            return Err(format!(
                "错误：目标执行目录不存在或不可访问：`{converted}`，已中止执行（避免回退到程序安装目录）。"
            ));
        }
        Some(candidate)
    } else {
        return Err(
            "错误：未识别到当前终端的有效工作目录，已中止直接执行（避免回退到程序安装目录）。请先在终端切到目标目录或确认工作区路径。".to_string()
        );
    };
    let executed_cwd = host_cwd.as_ref().map(|p| p.to_string_lossy().into_owned());

    if shell_id == "cmd" {
        return Ok(DirectCommandPlan {
            program: prog.unwrap_or("cmd.exe").to_string(),
            args: vec!["/D".to_string(), "/C".to_string(), command.to_string()],
            env: Vec::new(),
            host_cwd,
            executed_cwd,
        });
    }

    if shell_id == "git-bash" {
        // `CHERE_INVOKING=1` prevents MSYS2 / Git Bash `/etc/profile` from running `cd "$HOME"`,
        // ensuring `cmd.current_dir(host_cwd)` is preserved!
        return Ok(DirectCommandPlan {
            program: prog.unwrap_or("bash.exe").to_string(),
            args: vec!["-lc".to_string(), command.to_string()],
            env: vec![("CHERE_INVOKING".to_string(), "1".to_string())],
            host_cwd,
            executed_cwd,
        });
    }

    // PowerShell 7 (`pwsh`) or Windows PowerShell 5.1 (`powershell.exe`, default on Windows).
    let ps_prog = match shell_id {
        "pwsh" => prog.unwrap_or("pwsh.exe"),
        "powershell" => prog.unwrap_or("powershell.exe"),
        _ => "powershell.exe",
    };
    let wrapped = format!(
        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; $OutputEncoding = [System.Text.Encoding]::UTF8; {command}"
    );
    Ok(DirectCommandPlan {
        program: ps_prog.to_string(),
        args: vec![
            "-NoLogo".to_string(),
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            wrapped,
        ],
        env: Vec::new(),
        host_cwd,
        executed_cwd,
    })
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
        let proc_suffix = if let Some(active) = &p.active_block {
            if let Some(proc_info) = &active.process {
                let ports = if proc_info.listening_ports.is_empty() {
                    String::new()
                } else {
                    let list: Vec<String> = proc_info
                        .listening_ports
                        .iter()
                        .map(|pt| format!(":{pt}"))
                        .collect();
                    format!(" 端口:[{}]", list.join(","))
                };
                let mem_mb = proc_info.memory_bytes / (1024 * 1024);
                format!(
                    " | 运行中Block #{}: `{}` ({} PID:{}{} {}MB)",
                    active.id, active.command, proc_info.name, proc_info.pid, ports, mem_mb
                )
            } else {
                format!(" | 运行中Block #{}: `{}`", active.id, active.command)
            }
        } else {
            String::new()
        };
        lines.push(format!(
            "{marker} pane_id={} (短ID: {}) | 标题: {} | Shell: {} | 状态: {:?} | 目录: {}{}",
            p.id,
            p.id.short(),
            p.title,
            p.shell.name,
            p.agent_status,
            cwd,
            proc_suffix
        ));
    }
    lines.join("\n")
}

pub fn format_blocks_list(
    pane_id: PaneId,
    blocks: &[CommandBlock],
    active: Option<&CommandBlockSummary>,
    requested_block_id: Option<u64>,
    limit: usize,
) -> String {
    if let Some(bid) = requested_block_id {
        if let Some(found) = blocks.iter().find(|b| b.summary.id.0 == bid) {
            let state_str = match found.summary.state {
                BlockState::Running => "running".to_string(),
                BlockState::Completed { exit_code: Some(c) } => format!("exit={c}"),
                BlockState::Completed { exit_code: None } => "completed".to_string(),
                BlockState::Cancelled => "cancelled".to_string(),
            };
            let cwd = found.summary.cwd.as_deref().unwrap_or("(未知)");
            let out = found.plain_output();
            let body = if found.summary.alt_screen_used {
                "(全屏交互程序摘要块，无行输出)".to_string()
            } else if out.is_empty() {
                "(无标准输出)".to_string()
            } else {
                truncate_tool_output(&out, MAX_TOOL_READ_LINES, MAX_TOOL_OUTPUT_BYTES)
            };
            return format!(
                "分屏 #{} Block #{} | 命令: `{}` | 状态: {} | 目录: {} | 总行数: {}\n{}",
                pane_id.short(),
                found.summary.id,
                found.summary.command,
                state_str,
                cwd,
                found.summary.total_lines,
                body
            );
        }
        if let Some(act) = active
            && act.id.0 == bid
        {
            return format!(
                "分屏 #{} Block #{} 正在运行：`{}`（如需查看实时输出请调用 capture_pane）。",
                pane_id.short(),
                act.id,
                act.command
            );
        }
        return format!(
            "未在分屏 #{} 中找到 Block #{bid}（请先不传 block_id 调用 list_blocks 查看有效块 ID）。",
            pane_id.short()
        );
    }

    let mut lines = Vec::new();
    if let Some(act) = active {
        let proc_desc = if let Some(p) = &act.process {
            let ports: Vec<String> = p.listening_ports.iter().map(|pt| format!(":{pt}")).collect();
            format!(
                " | 进程: {} (PID {}, {}MB{})",
                p.name,
                p.pid,
                p.memory_bytes / (1024 * 1024),
                if ports.is_empty() {
                    String::new()
                } else {
                    format!(", 监听端口 {}", ports.join("/"))
                }
            )
        } else {
            String::new()
        };
        lines.push(format!(
            "[运行中] Block #{} | `{}`{}",
            act.id, act.command, proc_desc
        ));
    }

    let cap = limit.clamp(1, 30);
    let start = blocks.len().saturating_sub(cap);
    if blocks.is_empty() && active.is_none() {
        return format!("分屏 #{} 暂无已记录的命令/进程块。", pane_id.short());
    }
    lines.push(format!(
        "分屏 #{} 近期历史命令块（展示 {}/{} 个）：",
        pane_id.short(),
        blocks.len().saturating_sub(start),
        blocks.len()
    ));
    for b in &blocks[start..] {
        let st = match b.summary.state {
            BlockState::Running => "running".to_string(),
            BlockState::Completed { exit_code: Some(0) } => "✓ exit=0".to_string(),
            BlockState::Completed { exit_code: Some(c) } => format!("✗ exit={c}"),
            BlockState::Completed { exit_code: None } => "• done".to_string(),
            BlockState::Cancelled => "⊘ cancelled".to_string(),
        };
        let dur_ms = b
            .summary
            .finished_at_ms
            .map(|end| end.saturating_sub(b.summary.started_at_ms))
            .unwrap_or(0);
        lines.push(format!(
            "  Block #{} | {} | {}ms | {}行 | `{}`",
            b.summary.id, st, dur_ms, b.summary.total_lines, b.summary.command
        ));
    }
    truncate_tool_output(&lines.join("\n"), MAX_TOOL_READ_LINES, MAX_TOOL_OUTPUT_BYTES)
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

