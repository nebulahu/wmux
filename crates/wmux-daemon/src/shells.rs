use std::path::PathBuf;
use std::process::Command;
use wmux_protocol::model::ShellProfile;

const POWERSHELL_OSC7_INIT: &str = r#"if (-not $global:__wmuxPromptHooked) { $global:__wmuxPromptHooked = $true; $global:__wmuxLastHistId = (Get-History -Count 1 -ErrorAction SilentlyContinue).Id; $global:__wmuxOrigPrompt = (Get-Command prompt -ErrorAction SilentlyContinue).ScriptBlock; function global:prompt { $ok = $?; $lastEc = $global:LASTEXITCODE; $h = Get-History -Count 1 -ErrorAction SilentlyContinue; $hid = if ($h) { $h.Id } else { $null }; if ($hid -ne $global:__wmuxLastHistId) { $global:__wmuxLastHistId = $hid; $ec = if (-not $ok -or ($h -and $h.ExecutionStatus -ne 'Completed')) { if ($lastEc -and $lastEc -ne 0) { $lastEc } else { 1 } } else { 0 }; [Console]::Write("$([char]27)]133;D;$ec$([char]7)") }; $p = $executionContext.SessionState.Path.CurrentLocation.ProviderPath; if ($p) { [Console]::Write("$([char]27)]7;file:///$($p -replace '\\','/')$([char]7)") }; if ($global:__wmuxOrigPrompt) { & $global:__wmuxOrigPrompt } else { "PS $p> " } } }"#;

const GIT_BASH_PROMPT_COMMAND: &str = r#"__wmux_ec=$?; if [ -n "${__wmux_hist+x}" ]; then __wmux_cur=$(HISTTIMEFORMAT= history 1); if [ "$__wmux_cur" != "$__wmux_hist" ]; then printf '\033]133;D;%s\007' "$__wmux_ec"; __wmux_hist="$__wmux_cur"; fi; else __wmux_hist=$(HISTTIMEFORMAT= history 1); fi; printf '\033]7;file:///%s\007' "$(pwd -W 2>/dev/null || pwd)""#;

/// Non-invasive CMD prompt using ConEmu `OSC 9;9;"$p"` CWD reporting without enabling `/V:ON`.
pub const CMD_OSC9_PROMPT: &str = "$e]9;9;\"$p\"$e\\$p$g";

/// Non-invasive WSL bash `PROMPT_COMMAND` emitting `OSC 133;D;$?` (resilient to
/// `HISTCONTROL=ignoreboth` repeated commands) and `OSC 7` CWD (converting `/mnt/<drive>/...`
/// to Windows paths via `wslpath -w` when applicable).
pub const WSL_PROMPT_COMMAND: &str = r#"__wmux_ec=$?; if [ -n "${__wmux_ready+x}" ]; then printf '\033]133;D;%s\007' "$__wmux_ec"; else __wmux_ready=1; fi; case "$PWD" in /mnt/[a-zA-Z]/*|/mnt/[a-zA-Z]) __wmux_cwd=$(wslpath -w "$PWD" 2>/dev/null || printf '%s' "$PWD"); printf '\033]7;file:///%s\007' "${__wmux_cwd//\\//}" ;; *) printf '\033]7;file://%s\007' "$PWD" ;; esac"#;

pub const WSL_WSLENV: &str = "WMUX_PANE_ID/u:WMUX_WORKSPACE_ID/u:WMUX_TAB_ID/u:PROMPT_COMMAND/u";

/// Auto-detects installed Windows shells (PowerShell 7, Windows PowerShell, Git Bash, CMD, WSL).
pub fn detect_shells() -> Vec<ShellProfile> {
    let mut profiles = Vec::new();

    if let Some(pwsh) = find_in_path("pwsh.exe") {
        profiles.push(ShellProfile {
            id: "pwsh".to_string(),
            name: "PowerShell 7".to_string(),
            program: pwsh.to_string_lossy().into_owned(),
            args: vec![
                "-NoLogo".to_string(),
                "-NoExit".to_string(),
                "-Command".to_string(),
                POWERSHELL_OSC7_INIT.to_string(),
            ],
            env: Vec::new(),
        });
    }

    let win_ps = find_in_path("powershell.exe")
        .unwrap_or_else(|| PathBuf::from("powershell.exe"));
    profiles.push(ShellProfile {
        id: "powershell".to_string(),
        name: "Windows PowerShell".to_string(),
        program: win_ps.to_string_lossy().into_owned(),
        args: vec![
            "-NoLogo".to_string(),
            "-NoExit".to_string(),
            "-Command".to_string(),
            POWERSHELL_OSC7_INIT.to_string(),
        ],
        env: Vec::new(),
    });

    if let Some(bash) = detect_git_bash() {
        profiles.push(ShellProfile {
            id: "git-bash".to_string(),
            name: "Git Bash".to_string(),
            program: bash.to_string_lossy().into_owned(),
            args: vec!["--login".to_string(), "-i".to_string()],
            env: vec![(
                "PROMPT_COMMAND".to_string(),
                GIT_BASH_PROMPT_COMMAND.to_string(),
            )],
        });
    }

    let cmd_exe = find_in_path("cmd.exe").unwrap_or_else(|| PathBuf::from("cmd.exe"));
    profiles.push(ShellProfile {
        id: "cmd".to_string(),
        name: "Command Prompt".to_string(),
        program: cmd_exe.to_string_lossy().into_owned(),
        args: Vec::new(),
        env: vec![
            ("PROMPT".to_string(), CMD_OSC9_PROMPT.to_string()),
            ("WMUX_ESC".to_string(), "\x1b".to_string()),
        ],
    });

    for distro in detect_wsl_distros() {
        profiles.push(ShellProfile {
            id: format!("wsl-{}", distro.to_ascii_lowercase().replace(' ', "-")),
            name: format!("WSL ({distro})"),
            program: "wsl.exe".to_string(),
            args: vec!["-d".to_string(), distro],
            env: vec![
                ("PROMPT_COMMAND".to_string(), WSL_PROMPT_COMMAND.to_string()),
                ("WSLENV".to_string(), WSL_WSLENV.to_string()),
            ],
        });
    }

    profiles
}

fn find_in_path(exe: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn detect_git_bash() -> Option<PathBuf> {
    if let Some(git_exe) = find_in_path("git.exe")
        && let Some(git_root) = git_exe.parent().and_then(|p| p.parent())
    {
        let bash = git_root.join("bin").join("bash.exe");
        if bash.is_file() {
            return Some(bash);
        }
    }
    for candidate in [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files (x86)\Git\bin\bash.exe",
        r"E:\Git\bin\bash.exe",
        r"D:\Git\bin\bash.exe",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn detect_wsl_distros() -> Vec<String> {
    let Ok(output) = Command::new("wsl.exe").args(["-l", "-q"]).output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    // `wsl.exe -l -q` outputs UTF-16LE on Windows.
    let decoded = if output.stdout.len() >= 2 && output.stdout[1] == 0 {
        let u16s: Vec<u16> = output
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else {
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    decoded
        .lines()
        .map(|l| l.trim().trim_start_matches('\u{feff}'))
        .filter(|l| !l.is_empty() && !l.starts_with("docker-desktop"))
        .map(|s| s.to_string())
        .collect()
}
