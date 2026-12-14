//! Shell delimiter detection, continuation prompt inspection, and shell-specific
//! multiline submission encoding (PowerShell / Bash / CMD).

use crate::ui::warp_input::editor::normalize_newlines;
use wmux_protocol::model::PaneViewMode;

/// Detects an unclosed quote or grouping delimiter (`"`, `'`, `{`, `(`) that would trap
/// PowerShell / Bash / CMD in a hidden multi-line continuation prompt (`>> ` / `> ` / `More? `)
/// when submitted from the Warp input dock.
pub fn detect_unclosed_shell_delimiter(command: &str, shell_id: &str) -> Option<&'static str> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    let shell = ShellKind::from_id(shell_id);
    // PowerShell here-strings (`@"`..`"@` or `@'`..`'@`) use dedicated multi-line syntax.
    if shell == ShellKind::PowerShell && (trimmed.contains("@\"") || trimmed.contains("@'")) {
        return None;
    }

    let mut in_single = false;
    let mut in_double = false;
    let mut escape_next = false;
    let mut brace_depth: usize = 0;
    let mut paren_depth: usize = 0;

    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if escape_next {
            escape_next = false;
            i += 1;
            continue;
        }
        match shell {
            ShellKind::PowerShell => {
                if !in_single && ch == '`' {
                    escape_next = true;
                    i += 1;
                    continue;
                }
                if !in_double && ch == '\'' {
                    // PowerShell escapes `'` inside single-quoted strings as `''`.
                    if in_single && i + 1 < chars.len() && chars[i + 1] == '\'' {
                        i += 2;
                        continue;
                    }
                    in_single = !in_single;
                    i += 1;
                    continue;
                }
                if !in_single && ch == '"' {
                    in_double = !in_double;
                    i += 1;
                    continue;
                }
                if !in_single && !in_double && ch == '#' {
                    while i < chars.len() && chars[i] != '\n' {
                        i += 1;
                    }
                    continue;
                }
            }
            ShellKind::BashOrWsl => {
                if !in_single && ch == '\\' {
                    escape_next = true;
                    i += 1;
                    continue;
                }
                if !in_double && ch == '\'' {
                    in_single = !in_single;
                    i += 1;
                    continue;
                }
                if !in_single && ch == '"' {
                    in_double = !in_double;
                    i += 1;
                    continue;
                }
                if !in_single && !in_double && ch == '#' {
                    while i < chars.len() && chars[i] != '\n' {
                        i += 1;
                    }
                    continue;
                }
            }
            ShellKind::Cmd => {
                if !in_double && ch == '^' {
                    escape_next = true;
                    i += 1;
                    continue;
                }
                if ch == '"' {
                    in_double = !in_double;
                    i += 1;
                    continue;
                }
            }
        }
        if !in_single && !in_double {
            match ch {
                '{' => brace_depth += 1,
                '}' => brace_depth = brace_depth.saturating_sub(1),
                '(' => paren_depth += 1,
                ')' => paren_depth = paren_depth.saturating_sub(1),
                _ => {}
            }
        }
        i += 1;
    }

    if in_double {
        return Some("双引号 \"");
    }
    if in_single {
        return Some("单引号 '");
    }
    if brace_depth > 0 {
        return Some("花括号 {");
    }
    if paren_depth > 0 {
        return Some("圆括号 (");
    }
    None
}

/// Detects whether the underlying PTY is currently sitting at a shell multi-line continuation
/// prompt (PowerShell `>> `, CMD `More? `, Bash/Zsh `> ` / `dquote> ` / `quote> ` / etc.)
/// so the Warp UI can surface it instead of silently swallowing subsequent commands.
pub fn detect_shell_continuation_prompt(
    screen: &wmux_protocol::model::TerminalScreen,
) -> Option<String> {
    if screen.alt_screen || screen.rows_data.is_empty() {
        return None;
    }
    let row_to_str = |r: usize| -> String {
        let mut s = String::new();
        for cell in &screen.rows_data[r] {
            if !cell.flags.wide_spacer {
                s.push(cell.ch);
            }
        }
        s.trim_end().to_string()
    };

    let cursor_row = (screen.cursor.row as usize).min(screen.rows_data.len().saturating_sub(1));
    let mut check_row = cursor_row;
    let mut line = row_to_str(check_row);
    if line.trim().is_empty() && check_row > 0 {
        check_row -= 1;
        line = row_to_str(check_row);
    }
    let trimmed = line.trim_start();
    let is_cont = trimmed == ">>"
        || trimmed.starts_with(">> ")
        || trimmed == "More?"
        || trimmed.starts_with("More? ")
        || trimmed == ">"
        || trimmed.starts_with("> ")
        || trimmed.starts_with("dquote>")
        || trimmed.starts_with("quote>")
        || trimmed.starts_with("bquote>")
        || trimmed.starts_with("heredoc>")
        || trimmed.starts_with("brace>")
        || trimmed.starts_with("cmdsubst>")
        || trimmed.starts_with("pipe>");
    if !is_cont {
        return None;
    }

    let start_r = check_row.saturating_sub(2);
    let mut preview_lines = Vec::new();
    for r in start_r..=check_row {
        let txt = row_to_str(r);
        if !txt.trim().is_empty() {
            preview_lines.push(txt);
        }
    }
    Some(preview_lines.join("  |  "))
}

/// Single source of truth for deciding whether the Warp Command Input Editor should be active
/// instead of live PTY pass-through.
///
/// The editor is active ONLY when the pane is idle at prompt in `Blocks` mode (no running block,
/// not in Alt-Screen, not fullscreen-expanded, and not manually toggled to raw PTY mode).
pub fn should_use_warp_input(
    view_mode: PaneViewMode,
    is_running: bool,
    alt_screen: bool,
    running_fullscreen: bool,
    raw_pty_override: bool,
) -> bool {
    view_mode == PaneViewMode::Blocks
        && !is_running
        && !alt_screen
        && !running_fullscreen
        && !raw_pty_override
}

/// High-level action returned by [`WarpInputState::handle_key`] for clean host routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarpInputAction {
    /// Handled internally by the editor; caller should reset cursor blink and re-render.
    Consumed,
    /// Printable key; caller must NOT `stop_propagation()` so GPUI / Win32 IME translates
    /// it and commits text via `EntityInputHandler::replace_text_in_range`.
    PassToIme,
    /// Unhandled shortcut (e.g. global `Ctrl`/`Alt` chords); caller should pass to app keymap.
    Ignored,
    /// User submitted a non-empty command (Enter / Submit button).
    SubmitCommand(String),
    /// User copied or cut selected text (`Ctrl+C` with selection or `Ctrl+X`).
    CopyToClipboard(String),
    /// User requested paste (`Ctrl+V`); host should read clipboard and call `state.paste(&text)`.
    RequestPaste,
    /// User pressed `Ctrl+C` with empty buffer and no selection; host should send `\x03` to PTY.
    ForwardCtrlC,
    /// User pressed `Ctrl+Up` to focus the previous Block card.
    SelectPrevBlock,
    /// User pressed `Ctrl+Down` to focus the next Block card.
    SelectNextBlock,
    /// Editor focus state changed (e.g. Escape / click).
    FocusChanged(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    PowerShell,
    BashOrWsl,
    Cmd,
}

impl ShellKind {
    pub fn from_id(shell_id: &str) -> Self {
        let lower = shell_id.trim().to_ascii_lowercase();
        if lower == "cmd" || lower.contains("cmd.exe") || lower == "command prompt" {
            Self::Cmd
        } else if lower.contains("bash")
            || lower.starts_with("wsl")
            || lower.contains("zsh")
            || lower == "sh"
        {
            Self::BashOrWsl
        } else {
            Self::PowerShell
        }
    }

    pub fn default_path_separator(self) -> char {
        match self {
            Self::BashOrWsl => '/',
            Self::PowerShell | Self::Cmd => '\\',
        }
    }
}

/// Formats a command string for safe submission to a Windows ConPTY-hosted shell.
///
/// Guarantees:
/// - Never emits `\r\n` (prevents ConPTY / PSReadLine / readline double-execution bugs).
/// - Always terminates non-empty commands with a single `\r`.
/// - Handles multi-line commands cleanly per shell (`pwsh` / `powershell`, `git-bash` / `wsl`, `cmd`).
pub fn format_submission_for_shell(command: &str, shell_id: &str) -> Vec<u8> {
    format_submission_for_shell_with_options(command, shell_id, false)
}

/// Like [`format_submission_for_shell`], with optional xterm bracketed paste (`?2004h`) support
/// for preserving verbatim multi-line input in shells that have enabled it.
pub fn format_submission_for_shell_with_options(
    command: &str,
    shell_id: &str,
    bracketed_paste: bool,
) -> Vec<u8> {
    let normalized = normalize_newlines(command);
    let trimmed_end = normalized.trim_end_matches('\n');
    if trimmed_end.trim().is_empty() {
        return Vec::new();
    }

    let shell = ShellKind::from_id(shell_id);
    if !trimmed_end.contains('\n') {
        let mut out = Vec::with_capacity(trimmed_end.len() + 1);
        out.extend_from_slice(trimmed_end.as_bytes());
        out.push(b'\r');
        return out;
    }

    if bracketed_paste && shell == ShellKind::BashOrWsl {
        let mut out = Vec::with_capacity(trimmed_end.len() + 13);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(trimmed_end.as_bytes());
        out.extend_from_slice(b"\x1b[201~\r");
        return out;
    }

    let formatted = match shell {
        ShellKind::PowerShell => format_multiline_powershell(trimmed_end),
        ShellKind::BashOrWsl => format_multiline_bash(trimmed_end),
        ShellKind::Cmd => format_multiline_cmd(trimmed_end),
    };

    if formatted.trim().is_empty() {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(formatted.len() + 1);
    out.extend_from_slice(formatted.as_bytes());
    out.push(b'\r');
    out
}

fn format_multiline_powershell(text: &str) -> String {
    // PowerShell here-strings (`@"` / `@'`) require real line breaks.
    if text.contains("@\"") || text.contains("@'") {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len());
    let mut prev_open = false;

    for raw_line in text.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let starts_closing = trimmed.starts_with('}')
            || trimmed.starts_with(')')
            || trimmed.starts_with('|')
            || trimmed.starts_with("else")
            || trimmed.starts_with("elseif")
            || trimmed.starts_with("catch")
            || trimmed.starts_with("finally");

        let (segment, continued_by_backtick) = if let Some(stripped) = trimmed.strip_suffix('`') {
            (stripped.trim_end(), true)
        } else {
            (trimmed, false)
        };

        if !out.is_empty() {
            if prev_open || starts_closing {
                out.push(' ');
            } else {
                out.push_str("; ");
            }
        }
        out.push_str(segment);

        prev_open = continued_by_backtick
            || segment.ends_with('{')
            || segment.ends_with('(')
            || segment.ends_with('|')
            || segment.ends_with(',')
            || segment.ends_with("&&")
            || segment.ends_with("||");
    }

    out
}

fn format_multiline_bash(text: &str) -> String {
    // Heredocs (`<<`) require preserved LF newlines.
    if text.contains("<<") {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len());
    let mut prev_open = false;

    for raw_line in text.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let starts_continuation = trimmed.starts_with('|')
            || trimmed.starts_with("&&")
            || trimmed.starts_with("||")
            || trimmed == "done"
            || trimmed == "fi"
            || trimmed == "esac"
            || trimmed.starts_with("elif ")
            || trimmed == "else"
            || trimmed.starts_with('}')
            || trimmed.starts_with(')');

        let (segment, continued_by_backslash) = if let Some(stripped) = trimmed.strip_suffix('\\') {
            (stripped.trim_end(), true)
        } else {
            (trimmed, false)
        };

        if !out.is_empty() {
            if prev_open
                || (starts_continuation
                    && (trimmed.starts_with('|')
                        || trimmed.starts_with("&&")
                        || trimmed.starts_with("||")))
            {
                out.push(' ');
            } else {
                out.push_str("; ");
            }
        }
        out.push_str(segment);

        prev_open = continued_by_backslash
            || segment.ends_with('{')
            || segment.ends_with('(')
            || segment.ends_with('|')
            || segment.ends_with("&&")
            || segment.ends_with("||")
            || segment.ends_with("then")
            || segment.ends_with("do")
            || segment.ends_with("else");
    }

    out
}

fn format_multiline_cmd(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_caret = false;

    for raw_line in text.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (segment, continued_by_caret) = if let Some(stripped) = trimmed.strip_suffix('^') {
            (stripped.trim_end(), true)
        } else {
            (trimmed, false)
        };
        if !out.is_empty() {
            if prev_caret {
                out.push(' ');
            } else {
                out.push_str(" & ");
            }
        }
        out.push_str(segment);
        prev_caret = continued_by_caret;
    }

    out
}
