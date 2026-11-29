use std::path::Path;
use tokio::process::Command;
use wmux_protocol::model::GitInfo;

/// Probes git branch & dirty state asynchronously for a directory without blocking terminal I/O.
pub async fn probe_git_info(cwd: &str) -> Option<GitInfo> {
    if !Path::new(cwd).exists() {
        return None;
    }
    let mut cmd = Command::new("git");
    cmd.args(["status", "--porcelain=v2", "--branch"])
        .current_dir(cwd);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = cmd.output().await.ok()?;
    if !output.status.success() {
        return None;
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
