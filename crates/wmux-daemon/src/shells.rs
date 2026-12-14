use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use wmux_protocol::model::ShellProfile;

pub const POWERSHELL_OSC7_INIT: &str = r#"if (-not $global:__wmuxPromptHooked) { $global:__wmuxPromptHooked = $true; $global:__wmuxCmdActive = $false; $global:__wmuxPromptRan = $false; $global:__wmuxInPrompt = $false; $global:__wmuxInRl = $false; $global:__wmuxLastHistId = (Get-History -Count 1 -ErrorAction SilentlyContinue).Id; $global:__wmuxOrigPrompt = (Get-Command prompt -CommandType Function -ErrorAction SilentlyContinue).ScriptBlock; $global:__wmuxEmitCwd = { $loc = $executionContext.SessionState.Path.CurrentLocation; if ($loc -and $loc.Provider -and $loc.Provider.Name -eq 'FileSystem') { $p = $loc.ProviderPath -replace '^Microsoft\.PowerShell\.Core\\FileSystem::',''; if ($p) { $uri = try { ([System.Uri]$p).AbsoluteUri } catch { "file:///$($p -replace '\\','/')" }; [Console]::Write("$([char]27)]7;$uri$([char]7)") } } }; $global:__wmuxPromptFn = { $ok = $?; $lastEc = $global:LASTEXITCODE; if ($global:__wmuxInPrompt) { if ($global:__wmuxOrigPrompt) { return (& $global:__wmuxOrigPrompt) }; return "PS $($executionContext.SessionState.Path.CurrentLocation.ProviderPath)> " }; $global:__wmuxInPrompt = $true; try { $global:__wmuxPromptRan = $true; $h = Get-History -Count 1 -ErrorAction SilentlyContinue; $hid = if ($h) { $h.Id } else { $null }; if ($global:__wmuxCmdActive -or $hid -ne $global:__wmuxLastHistId) { $global:__wmuxCmdActive = $false; $global:__wmuxLastHistId = $hid; $ec = if (-not $ok -or ($h -and $h.ExecutionStatus -ne 'Completed')) { if ($lastEc -and $lastEc -ne 0) { $lastEc } else { 1 } } else { 0 }; [Console]::Write("$([char]27)]133;D;$ec$([char]7)") }; try { $curRl = (Get-Command PSConsoleHostReadLine -CommandType Function -ErrorAction SilentlyContinue).ScriptBlock; if ($curRl -and $curRl -ne $global:__wmuxReadLineFn) { $global:__wmuxOrigReadLine = $curRl; Set-Item Function:\global:PSConsoleHostReadLine $global:__wmuxReadLineFn } } catch {}; & $global:__wmuxEmitCwd; [Console]::Write("$([char]27)]133;A$([char]7)"); if ($null -ne $lastEc) { $global:LASTEXITCODE = $lastEc }; $p = $executionContext.SessionState.Path.CurrentLocation.ProviderPath; $pr = try { if ($global:__wmuxOrigPrompt) { & $global:__wmuxOrigPrompt } else { "PS $p> " } } catch { "PS $p> " }; "$pr$([char]27)]133;B$([char]7)" } finally { $global:__wmuxInPrompt = $false } }; $global:__wmuxReadLineFn = { if ($global:__wmuxInRl) { if ($global:__wmuxOrigReadLine) { return (& $global:__wmuxOrigReadLine) }; return '' }; $global:__wmuxInRl = $true; try { if (-not $global:__wmuxPromptRan) { try { $curP = (Get-Command prompt -CommandType Function -ErrorAction SilentlyContinue).ScriptBlock; if ($curP -and $curP -ne $global:__wmuxPromptFn) { $global:__wmuxOrigPrompt = $curP; Set-Item Function:\global:prompt $global:__wmuxPromptFn } } catch {}; & $global:__wmuxEmitCwd; if ($global:__wmuxCmdActive) { $global:__wmuxCmdActive = $false; [Console]::Write("$([char]27)]133;D$([char]7)$([char]27)]133;B$([char]7)") } }; $global:__wmuxPromptRan = $false; $line = & $global:__wmuxOrigReadLine; if ($line -and $line.Trim().Length -gt 0) { $global:__wmuxCmdActive = $true; $clean = ($line.Trim() -replace '[\r\n]+', ' '); if ($clean.Length -gt 2048) { $clean = $clean.Substring(0, 2048) }; $enc = [Uri]::EscapeDataString($clean); [Console]::Write("$([char]27)]133;C;cmdline=$enc$([char]7)") }; return $line } finally { $global:__wmuxInRl = $false } }; try { Set-Item Function:\global:prompt $global:__wmuxPromptFn } catch {}; try { $origRl = (Get-Command PSConsoleHostReadLine -CommandType Function -ErrorAction SilentlyContinue).ScriptBlock; if ($origRl -and $origRl -ne $global:__wmuxReadLineFn) { $global:__wmuxOrigReadLine = $origRl; Set-Item Function:\global:PSConsoleHostReadLine $global:__wmuxReadLineFn } } catch {} }"#;

/// Non-invasive Git Bash `PROMPT_COMMAND` using an explicit `__wmux_cmd_active` flag set in `PS0`
/// (in-shell arithmetic parameter expansion, zero subshell fork) so repeated commands and
/// `HISTCONTROL=ignoredups/ignorespace` commands always emit `OSC 133;D;$?` after `OSC 133;C`,
/// while empty Enters emit neither. Idempotently preserves `133;B` in `PS1` and `133;C` in `PS0`.
pub const GIT_BASH_PROMPT_COMMAND: &str = r#"__wmux_ec=$?; if [ "${__wmux_cmd_active:-0}" = "1" ]; then __wmux_cmd_active=0; printf '\033]133;D;%s\007' "$__wmux_ec"; fi; __wmux_p=$(pwd -W 2>/dev/null || pwd); printf '\033]7;file:///%s\007\033]133;A\007' "${__wmux_p//%/%25}"; case "${PS1:-}" in *'133;B'*) ;; *) PS1="${PS1:-}\[\033]133;B\007\]" ;; esac; case "${PS0:-}" in *'133;C'*) ;; *) PS0="${PS0:-}"'${PS0:$((__wmux_cmd_active=1)):0}'$'\033]133;C\007' ;; esac"#;

/// Non-invasive CMD prompt using ConEmu `OSC 9;9;"$p"` CWD reporting and `OSC 133;A/B`
/// prompt boundaries without enabling `/V:ON`.
pub const CMD_OSC9_PROMPT: &str = "$e]9;9;\"$p\"$e\\$e]133;A$e\\$p$g$e]133;B$e\\";

/// Non-invasive WSL bash `PROMPT_COMMAND` emitting `OSC 133;D;$?`, `OSC 7` CWD (converting
/// `/mnt/<drive>/...` to Windows paths via `wslpath -w`), `OSC 133;A`, plus idempotent `PS1`/`PS0`
/// hooks for `OSC 133;B` and `OSC 133;C`.
pub const WSL_PROMPT_COMMAND: &str = r#"__wmux_ec=$?; if [ "${__wmux_cmd_active:-0}" = "1" ]; then __wmux_cmd_active=0; printf '\033]133;D;%s\007' "$__wmux_ec"; fi; case "$PWD" in /mnt/[a-zA-Z]/*|/mnt/[a-zA-Z]) __wmux_cwd=$(wslpath -w "$PWD" 2>/dev/null || printf '%s' "$PWD"); __wmux_cwd="${__wmux_cwd//\\//}"; printf '\033]7;file:///%s\007' "${__wmux_cwd//%/%25}" ;; *) printf '\033]7;file://%s\007' "${PWD//%/%25}" ;; esac; printf '\033]133;A\007'; case "${PS1:-}" in *'133;B'*) ;; *) PS1="${PS1:-}\[\033]133;B\007\]" ;; esac; case "${PS0:-}" in *'133;C'*) ;; *) PS0="${PS0:-}"'${PS0:$((__wmux_cmd_active=1)):0}'$'\033]133;C\007' ;; esac"#;

pub const WSL_WSLENV: &str =
    "WMUX_PANE_ID/u:WMUX_WORKSPACE_ID/u:WMUX_TAB_ID/u:PROMPT_COMMAND/u:ZDOTDIR/p";

const WSL_ZSH_ZSHENV: &str = concat!(
    "__wmux_shim_dir=\"$ZDOTDIR\"\n",
    "__wmux_user_zdotdir=\"${WMUX_ORIG_ZDOTDIR:-$HOME}\"\n",
    "if [ -f \"$__wmux_user_zdotdir/.zshenv\" ]; then\n",
    "  ZDOTDIR=\"$__wmux_user_zdotdir\"\n",
    "  source \"$__wmux_user_zdotdir/.zshenv\"\n",
    "fi\n",
    "if [[ -o interactive ]]; then\n",
    "  export ZDOTDIR=\"$__wmux_shim_dir\"\n",
    "else\n",
    "  export ZDOTDIR=\"$__wmux_user_zdotdir\"\n",
    "fi\n",
);

const WSL_ZSH_ZPROFILE: &str = concat!(
    "__wmux_user_zdotdir=\"${WMUX_ORIG_ZDOTDIR:-$HOME}\"\n",
    "[ -f \"$__wmux_user_zdotdir/.zprofile\" ] && source \"$__wmux_user_zdotdir/.zprofile\"\n",
);

const WSL_ZSH_ZLOGIN: &str = concat!(
    "__wmux_user_zdotdir=\"${WMUX_ORIG_ZDOTDIR:-$HOME}\"\n",
    "[ -f \"$__wmux_user_zdotdir/.zlogin\" ] && source \"$__wmux_user_zdotdir/.zlogin\"\n",
);

const WSL_ZSH_ZSHRC: &str = concat!(
    "__wmux_user_zdotdir=\"${WMUX_ORIG_ZDOTDIR:-$HOME}\"\n",
    "if [ -n \"${WMUX_ORIG_ZDOTDIR:-}\" ]; then\n",
    "  export ZDOTDIR=\"$WMUX_ORIG_ZDOTDIR\"\n",
    "else\n",
    "  unset ZDOTDIR\n",
    "fi\n",
    "[ -f \"$__wmux_user_zdotdir/.zshrc\" ] && source \"$__wmux_user_zdotdir/.zshrc\"\n",
    "if [ -z \"${__wmux_zsh_hooked:-}\" ]; then\n",
    "  __wmux_zsh_hooked=1\n",
    "  autoload -Uz add-zsh-hook 2>/dev/null || true\n",
    "  __wmux_zsh_precmd() {\n",
    "    local __ec=$?\n",
    "    if [ -n \"${__wmux_cmd_active:-}\" ]; then\n",
    "      unset __wmux_cmd_active\n",
    "      printf '\\033]133;D;%s\\007' \"$__ec\"\n",
    "    fi\n",
    "    case \"$PWD\" in\n",
    "      /mnt/[a-zA-Z]/*|/mnt/[a-zA-Z])\n",
    "        local __cwd\n",
    "        __cwd=$(wslpath -w \"$PWD\" 2>/dev/null || printf '%s' \"$PWD\")\n",
    "        printf '\\033]7;file:///%s\\007' \"${__cwd//\\\\//}\"\n",
    "        ;;\n",
    "      *)\n",
    "        printf '\\033]7;file://%s\\007' \"$PWD\"\n",
    "        ;;\n",
    "    esac\n",
    "    printf '\\033]133;A\\007'\n",
    "    if [[ \"$PROMPT\" != *$'\\033]133;B\\007'* ]]; then\n",
    "      PROMPT=\"${PROMPT}%{\\033]133;B\\007%}\"\n",
    "    fi\n",
    "  }\n",
    "  __wmux_zsh_preexec() {\n",
    "    __wmux_cmd_active=1\n",
    "    local __raw=\"$1\"\n",
    "    local __enc=\"${__raw//$'\n'/ }\"\n",
    "    __enc=\"${__enc//%/%25}\"\n",
    "    __enc=\"${__enc//;/%3B}\"\n",
    "    __enc=\"${__enc// /%20}\"\n",
    "    printf '\\033]133;C;cmdline=%s\\007' \"$__enc\"\n",
    "  }\n",
    "  add-zsh-hook precmd __wmux_zsh_precmd 2>/dev/null || precmd_functions+=(__wmux_zsh_precmd)\n",
    "  add-zsh-hook preexec __wmux_zsh_preexec 2>/dev/null || preexec_functions+=(__wmux_zsh_preexec)\n",
    "fi\n",
);

/// Writes non-invasive LF-only zsh startup shims (`ZDOTDIR`) that preserve the user's real
/// `~/.zshenv` / `~/.zshrc` while registering `OSC 133;A/B/C/D` and `OSC 7` hooks for WSL zsh.
pub fn ensure_wsl_zsh_integration_at(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("failed to create WSL zsh integration dir {}", dir.display()))?;
    for (name, body) in [
        (".zshenv", WSL_ZSH_ZSHENV),
        (".zprofile", WSL_ZSH_ZPROFILE),
        (".zshrc", WSL_ZSH_ZSHRC),
        (".zlogin", WSL_ZSH_ZLOGIN),
    ] {
        let target = dir.join(name);
        let needs_write = std::fs::read(&target)
            .map(|existing| existing != body.as_bytes())
            .unwrap_or(true);
        if needs_write {
            std::fs::write(&target, body.as_bytes())
                .with_context(|| format!("failed to write {}", target.display()))?;
        }
    }
    Ok(())
}

fn prepare_default_wsl_zsh_integration() -> Option<PathBuf> {
    let dir = dirs::config_dir()?
        .join("wmux")
        .join("shell-integration")
        .join("zsh");
    ensure_wsl_zsh_integration_at(&dir).ok()?;
    Some(dir)
}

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

    let wsl_zsh_dir = prepare_default_wsl_zsh_integration();
    for distro in detect_wsl_distros() {
        let mut wsl_env = vec![
            ("PROMPT_COMMAND".to_string(), WSL_PROMPT_COMMAND.to_string()),
            ("WSLENV".to_string(), WSL_WSLENV.to_string()),
        ];
        if let Some(ref zdir) = wsl_zsh_dir {
            wsl_env.push(("ZDOTDIR".to_string(), zdir.to_string_lossy().into_owned()));
        }
        profiles.push(ShellProfile {
            id: format!("wsl-{}", distro.to_ascii_lowercase().replace(' ', "-")),
            name: format!("WSL ({distro})"),
            program: "wsl.exe".to_string(),
            args: vec!["-d".to_string(), distro],
            env: wsl_env,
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
    let mut cmd = Command::new("wsl.exe");
    cmd.args(["-l", "-q"]).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(output) = cmd.output() else {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wsl_zsh_integration_writes_lf_only_shims_with_osc133_and_osc7() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = dir.path().join("zsh");
        ensure_wsl_zsh_integration_at(&target).unwrap();

        assert!(WSL_WSLENV.contains("ZDOTDIR/p"));
        for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin"] {
            let content = std::fs::read_to_string(target.join(name)).unwrap();
            assert!(
                !content.contains('\r'),
                "{name} must use LF line endings for WSL zsh"
            );
        }
        let zshrc = std::fs::read_to_string(target.join(".zshrc")).unwrap();
        assert!(zshrc.contains("source \"$__wmux_user_zdotdir/.zshrc\""));
        assert!(zshrc.contains("133;A"));
        assert!(zshrc.contains("133;B"));
        assert!(zshrc.contains("133;C;cmdline="));
        assert!(zshrc.contains("133;D;"));
        assert!(zshrc.contains("wslpath -w"));
    }

    #[test]
    fn git_bash_and_wsl_hooks_use_explicit_cmd_active_flag_not_history_diff() {
        for hook in [GIT_BASH_PROMPT_COMMAND, WSL_PROMPT_COMMAND] {
            assert!(
                hook.contains("__wmux_cmd_active"),
                "hook must track explicit __wmux_cmd_active flag: {hook}"
            );
            assert!(
                !hook.contains("history 1"),
                "hook must not rely on `history 1` diff (breaks repeated & space-prefixed commands): {hook}"
            );
            assert!(hook.contains("133;A"));
            assert!(hook.contains("133;B"));
            assert!(hook.contains("133;C"));
            assert!(hook.contains("133;D;"));
        }
    }

    #[test]
    fn powershell_hook_guards_reentrancy_and_self_heals_redefined_prompt() {
        assert!(POWERSHELL_OSC7_INIT.contains("$global:__wmuxPromptFn"));
        assert!(POWERSHELL_OSC7_INIT.contains("$global:__wmuxReadLineFn"));
        assert!(POWERSHELL_OSC7_INIT.contains("$global:__wmuxPromptRan"));
        assert!(POWERSHELL_OSC7_INIT.contains("$global:__wmuxInPrompt"));
        assert!(POWERSHELL_OSC7_INIT.contains("$global:__wmuxEmitCwd"));
        assert!(POWERSHELL_OSC7_INIT.contains("Provider.Name -eq 'FileSystem'"));
        assert!(POWERSHELL_OSC7_INIT.contains("AbsoluteUri"));
        assert!(POWERSHELL_OSC7_INIT.contains("133;A"));
        assert!(POWERSHELL_OSC7_INIT.contains("133;B"));
        assert!(POWERSHELL_OSC7_INIT.contains("133;C;cmdline="));
        assert!(POWERSHELL_OSC7_INIT.contains("133;D;"));
    }
}
