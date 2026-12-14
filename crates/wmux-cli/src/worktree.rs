use crate::project_config::{canonical_or_normalized, sha256_hex};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn run_git(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.output()
        .with_context(|| format!("无法执行 git 命令（目录: {}）", dir.display()))
}

fn run_git_readonly(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut cmd = Command::new("git");
    cmd.arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.output()
        .with_context(|| format!("无法执行 git 命令（目录: {}）", dir.display()))
}

pub fn validate_branch_name(raw: &str) -> Result<String> {
    let b = raw.trim();
    if b.is_empty() {
        bail!("Git 分支名不能为空");
    }
    if b == "@" {
        bail!("无效的 Git 分支名 `@`");
    }
    if b.starts_with('-') || b.starts_with('.') || b.starts_with('/') {
        bail!("无效的 Git 分支名 `{b}`：不能以 `-`、`.` 或 `/` 开头");
    }
    if b.ends_with('/') || b.ends_with('.') || b.ends_with(".lock") {
        bail!("无效的 Git 分支名 `{b}`");
    }
    if b.contains("..")
        || b.contains("//")
        || b.contains("@{")
        || b.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
    {
        bail!("无效的 Git 分支名 `{b}`：包含非法字符或序列");
    }
    for seg in b.split('/') {
        if seg.is_empty() || seg.starts_with('.') || seg.ends_with('.') || seg.ends_with(".lock") {
            bail!("无效的 Git 分支名 `{b}`：路径段 `{seg}` 不合法");
        }
    }
    Ok(b.to_string())
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub fn sanitize_branch_slug(branch: &str) -> String {
    let mut out = String::with_capacity(branch.len());
    let mut lossy = false;
    for ch in branch.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            if ch != '/' {
                lossy = true;
            }
            if !out.ends_with('-') {
                out.push('-');
            }
        }
    }
    let mut slug = out.trim_matches(['-', '.']).to_string();
    if slug.is_empty() {
        slug = "worktree".to_string();
        lossy = true;
    }
    if is_windows_reserved_device_name(&slug) {
        slug = format!("wt-{slug}");
    }
    if lossy {
        let tag = &sha256_hex(branch.as_bytes())[..6];
        slug = format!("{slug}-{tag}");
    }
    slug
}

fn resolve_main_repo_root(dir: &Path) -> Result<PathBuf> {
    let out = run_git_readonly(dir, &["rev-parse", "--git-common-dir", "--show-toplevel"])?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "目录 `{}` 不是有效的 Git 仓库: {}",
            dir.display(),
            stderr.trim()
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines().map(str::trim).filter(|l| !l.is_empty());
    let common_raw = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("无法解析 Git common dir"))?;
    let toplevel_raw = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("无法解析 Git toplevel"))?;

    let common_path = {
        let p = Path::new(common_raw);
        if p.is_absolute() {
            canonical_or_normalized(p)
        } else {
            canonical_or_normalized(&dir.join(p))
        }
    };
    if common_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(".git"))
        && let Some(parent) = common_path.parent()
    {
        return Ok(canonical_or_normalized(parent));
    }
    Ok(canonical_or_normalized(Path::new(toplevel_raw)))
}

#[derive(Debug, Clone)]
pub struct CreatedWorktree {
    pub main_repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub created_new_branch: bool,
}

/// Creates a Git Worktree for `branch` in sibling directory `<repo_parent>/<repo_name>-wt/<branch_slug>`.
/// Automatically attaches an existing local branch or creates a new branch (`-b`) from `base_ref` (or `HEAD`).
pub fn create_git_worktree(
    repo_dir: &Path,
    branch: &str,
    base_ref: Option<&str>,
) -> Result<CreatedWorktree> {
    let branch = validate_branch_name(branch)?;
    if let Some(base) = base_ref.map(str::trim).filter(|s| !s.is_empty())
        && base.starts_with('-')
    {
        bail!("无效的基线引用 `{base}`");
    }

    let main_repo_root = resolve_main_repo_root(repo_dir)?;
    let repo_name = main_repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("repo");
    let wt_parent = match main_repo_root.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(format!("{repo_name}-wt")),
        _ => bail!(
            "仓库根目录 `{}` 无父目录（如盘符根目录），无法在同级创建 Worktree 目录",
            main_repo_root.display()
        ),
    };
    std::fs::create_dir_all(&wt_parent)
        .with_context(|| format!("创建 Worktree 父目录 `{}` 失败", wt_parent.display()))?;

    let mut slug = sanitize_branch_slug(&branch);
    let mut target_dir = wt_parent.join(&slug);
    if target_dir.exists() {
        // Distinguish colliding slugs (e.g. `feat/a-b` vs `feat-a/b` or case variants on NTFS)
        // with a deterministic short hash suffix before failing.
        let tag = &sha256_hex(branch.as_bytes())[..6];
        slug = format!("{slug}-{tag}");
        target_dir = wt_parent.join(&slug);
        if target_dir.exists() {
            bail!(
                "目标 Worktree 目录 `{}` 已存在，请更换分支名或先清理旧目录",
                target_dir.display()
            );
        }
    }

    let ref_name = format!("refs/heads/{branch}");
    let branch_exists = run_git_readonly(&main_repo_root, &["show-ref", "--verify", "--quiet", &ref_name])
        .map(|o| o.status.success())
        .unwrap_or(false);

    let target_str = target_dir.to_string_lossy().into_owned();
    let add_out = if branch_exists {
        run_git(&main_repo_root, &["worktree", "add", "--", &target_str, &branch])?
    } else if let Some(base) = base_ref.map(str::trim).filter(|s| !s.is_empty()) {
        run_git(
            &main_repo_root,
            &["worktree", "add", "-b", &branch, "--", &target_str, base],
        )?
    } else {
        run_git(
            &main_repo_root,
            &["worktree", "add", "-b", &branch, "--", &target_str],
        )?
    };

    if !add_out.status.success() {
        let stderr = String::from_utf8_lossy(&add_out.stderr);
        bail!("创建 Git Worktree 失败: {}", stderr.trim());
    }

    Ok(CreatedWorktree {
        main_repo_root,
        worktree_path: canonical_or_normalized(&target_dir),
        branch,
        created_new_branch: !branch_exists,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedWorktreeStatus {
    pub worktree_path: PathBuf,
    pub main_repo_root: PathBuf,
    pub branch: Option<String>,
    pub is_dirty: bool,
    pub dirty_entries: Vec<String>,
}

fn path_starts_with_case_aware(target: &Path, prefix: &Path) -> bool {
    if cfg!(windows) {
        let t: Vec<String> = target
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        let p: Vec<String> = prefix
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        !p.is_empty() && t.len() >= p.len() && t[..p.len()] == p[..]
    } else {
        target.starts_with(prefix)
    }
}

/// Inspects `dir` and returns `Some(LinkedWorktreeStatus)` ONLY when `dir` belongs to a
/// secondary linked Git Worktree (never returns `Some` for the main repository checkout).
/// Supports standard repos, bare-repo linked worktrees, and unborn/orphan branches.
pub fn inspect_linked_worktree(dir: &Path) -> Option<LinkedWorktreeStatus> {
    if !dir.exists() {
        return None;
    }
    let out = run_git_readonly(
        dir,
        &["rev-parse", "--git-dir", "--git-common-dir", "--show-toplevel"],
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 3 {
        return None;
    }
    let resolve_rel = |raw: &str| -> PathBuf {
        let p = Path::new(raw);
        if p.is_absolute() {
            canonical_or_normalized(p)
        } else {
            canonical_or_normalized(&dir.join(p))
        }
    };
    let git_dir = resolve_rel(lines[0]);
    let common_dir = resolve_rel(lines[1]);
    let toplevel = canonical_or_normalized(Path::new(lines[2]));

    // Linked worktrees strictly live under `<common_dir>/worktrees/<name>`.
    let worktrees_meta_dir = common_dir.join("worktrees");
    if !path_starts_with_case_aware(&git_dir, &worktrees_meta_dir) {
        return None;
    }

    // For normal repos `common_dir` is `<main_repo>/.git` -> parent is `<main_repo>`.
    // For bare repos `common_dir` IS the bare repo directory itself (`git -C <bare.git> worktree remove` works directly).
    let main_repo_root = if common_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(".git"))
    {
        common_dir
            .parent()
            .map(canonical_or_normalized)
            .unwrap_or(common_dir)
    } else {
        common_dir
    };

    // Query branch independently so unborn/orphan branches still succeed.
    let branch = run_git_readonly(&toplevel, &["symbolic-ref", "--short", "-q", "HEAD"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    let (is_dirty, dirty_entries) =
        query_dirty_entries(&toplevel).unwrap_or((true, vec!["无法读取 git status".to_string()]));
    Some(LinkedWorktreeStatus {
        worktree_path: toplevel,
        main_repo_root,
        branch,
        is_dirty,
        dirty_entries,
    })
}

fn query_dirty_entries(worktree_path: &Path) -> Result<(bool, Vec<String>)> {
    let out = run_git_readonly(worktree_path, &["status", "--porcelain"])?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git status 失败: {}", stderr.trim());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let entries: Vec<String> = stdout
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .take(20)
        .map(ToString::to_string)
        .collect();
    Ok((!entries.is_empty(), entries))
}

/// Safely removes a linked Git Worktree. Refuses to delete dirty worktrees unless `force == true`.
pub fn remove_git_worktree(status: &LinkedWorktreeStatus, force: bool) -> Result<()> {
    remove_git_worktree_with_retry(status, force, 0)
}

/// Removes a linked Git Worktree, retrying transient Windows file-lock/access errors up to
/// `max_wait_ms` while recently closed ConPTY shells release directory handles.
pub fn remove_git_worktree_with_retry(
    status: &LinkedWorktreeStatus,
    force: bool,
    max_wait_ms: u64,
) -> Result<()> {
    if !force {
        let (still_dirty, entries) = query_dirty_entries(&status.worktree_path)?;
        if still_dirty {
            bail!(
                "Worktree `{}` 存在 {} 项未提交改动，已拒绝清理（{}）",
                status.worktree_path.display(),
                entries.len(),
                entries.first().map(String::as_str).unwrap_or("")
            );
        }
    }

    let wt_str = status.worktree_path.to_string_lossy().into_owned();
    let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
    let mut attempt = 0u64;
    loop {
        let out = if force {
            run_git(
                &status.main_repo_root,
                &["worktree", "remove", "--force", "--", &wt_str],
            )?
        } else {
            run_git(
                &status.main_repo_root,
                &["worktree", "remove", "--", &wt_str],
            )?
        };
        if out.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let lower = stderr.to_ascii_lowercase();
        let is_transient_lock = lower.contains("permission denied")
            || lower.contains("access is denied")
            || lower.contains("failed to delete")
            || lower.contains("device or resource busy")
            || lower.contains("directory not empty");
        if is_transient_lock && Instant::now() < deadline {
            attempt += 1;
            std::thread::sleep(Duration::from_millis((120 * attempt).min(400)));
            continue;
        }
        bail!("清理 Git Worktree 失败: {stderr}");
    }
}
