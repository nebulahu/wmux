use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use wmux_protocol::model::GitInfo;

const GIT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Walks ancestor directories from `cwd` to locate the real `.git` metadata directory,
/// handling both normal repositories and linked Git Worktrees (`.git` pointer files).
pub fn resolve_git_dir(cwd: &Path) -> Option<PathBuf> {
    let mut cur = if cwd.is_file() {
        cwd.parent()?
    } else {
        cwd
    };
    loop {
        let dot_git = cur.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file()
            && let Ok(raw) = std::fs::read_to_string(&dot_git)
            && let Some(line) = raw.lines().next()
            && let Some(rest) = line.trim().strip_prefix("gitdir:")
        {
            let target = Path::new(rest.trim());
            let resolved = if target.is_absolute() {
                target.to_path_buf()
            } else {
                cur.join(target)
            };
            if resolved.is_dir() {
                return Some(resolved);
            }
        }
        cur = cur.parent()?;
    }
}

/// Checks whether Git currently holds an index lock file (`<git_dir>/index.lock`).
pub fn has_git_index_lock(git_dir: &Path) -> bool {
    git_dir.join("index.lock").exists()
}

/// Reads the current branch name directly from `<git_dir>/HEAD` without spawning `git.exe`
/// or acquiring any repository locks.
pub fn read_head_branch_lockfree(git_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(ref_path) = trimmed.strip_prefix("ref:") {
        let ref_name = ref_path.trim();
        let branch = ref_name
            .strip_prefix("refs/heads/")
            .unwrap_or(ref_name)
            .trim();
        if branch.is_empty() {
            None
        } else {
            Some(branch.to_string())
        }
    } else {
        Some("detached".to_string())
    }
}

/// Probes git branch & dirty state asynchronously for a directory without blocking terminal I/O
/// or creating/contending on `.git/index.lock`.
pub async fn probe_git_info(cwd: &str) -> Option<GitInfo> {
    let cwd_path = Path::new(cwd);
    if !cwd_path.exists() {
        return None;
    }

    // Fast-path lock safety: if another Git process (e.g. `git checkout` / `git switch` / `git rebase`)
    // currently holds `index.lock`, never spawn `git status` against that repo. Read `HEAD` lock-free.
    let git_dir = resolve_git_dir(cwd_path);
    if let Some(ref gdir) = git_dir
        && has_git_index_lock(gdir)
    {
        return read_head_branch_lockfree(gdir).map(|branch| GitInfo {
            branch,
            dirty: false,
        });
    }

    let mut cmd = Command::new("git");
    cmd.args(["--no-optional-locks", "status", "--porcelain=v2", "--branch"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .current_dir(cwd_path);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = match tokio::time::timeout(GIT_PROBE_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => out,
        _ => {
            return git_dir
                .as_deref()
                .and_then(read_head_branch_lockfree)
                .map(|branch| GitInfo {
                    branch,
                    dirty: false,
                });
        }
    };
    if !output.status.success() {
        return git_dir
            .as_deref()
            .and_then(read_head_branch_lockfree)
            .map(|branch| GitInfo {
                branch,
                dirty: false,
            });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut branch = None;
    let mut dirty = false;
    for line in stdout.lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            let head = head.trim();
            if head != "(detached)" {
                branch = Some(head.to_string());
            } else {
                branch = Some("detached".to_string());
            }
        } else if !line.starts_with('#') && !line.trim().is_empty() {
            dirty = true;
        }
    }
    branch.map(|branch| GitInfo { branch, dirty })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "wmux_git_test_{label}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn resolve_git_dir_handles_standard_and_linked_worktree() {
        let root = unique_temp_dir("resolve");
        let main_repo = root.join("main_repo");
        let dot_git = main_repo.join(".git");
        let nested = main_repo.join("src").join("nested");
        std::fs::create_dir_all(&dot_git).unwrap();
        std::fs::create_dir_all(&nested).unwrap();

        assert_eq!(resolve_git_dir(&nested).as_deref(), Some(dot_git.as_path()));

        let wt_git_dir = dot_git.join("worktrees").join("wt1");
        std::fs::create_dir_all(&wt_git_dir).unwrap();
        let linked_wt = root.join("linked_wt");
        std::fs::create_dir_all(&linked_wt).unwrap();
        std::fs::write(
            linked_wt.join(".git"),
            format!("gitdir: {}\n", wt_git_dir.display()),
        )
        .unwrap();

        assert_eq!(
            resolve_git_dir(&linked_wt).as_deref(),
            Some(wt_git_dir.as_path())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn probe_git_info_reads_head_lockfree_when_index_lock_exists() {
        let root = unique_temp_dir("lockfree");
        let dot_git = root.join(".git");
        std::fs::create_dir_all(&dot_git).unwrap();
        std::fs::write(dot_git.join("HEAD"), "ref: refs/heads/codex/fix-issue-11\n").unwrap();
        std::fs::write(dot_git.join("index.lock"), b"").unwrap();

        assert!(has_git_index_lock(&dot_git));
        let info = probe_git_info(root.to_str().unwrap())
            .await
            .expect("lock-free probe should still return branch");
        assert_eq!(info.branch, "codex/fix-issue-11");
        assert!(!info.dirty);

        // Detached HEAD hash should report `"detached"`, matching `probe_git_info`.
        std::fs::write(
            dot_git.join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        assert_eq!(
            read_head_branch_lockfree(&dot_git).as_deref(),
            Some("detached")
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
