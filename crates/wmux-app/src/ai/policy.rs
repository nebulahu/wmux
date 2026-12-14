//! Deterministic heuristics & safety policies: input routing, shell command risk
//! allowlisting, terminal error detection, screen text extraction, and Markdown splitting.

use crate::ai::{DetectedTerminalError, InputRoute, MarkdownSegment, RiskLevel};
use wmux_protocol::model::{AgentStatus, TerminalCell};

const KNOWN_SHELL_COMMANDS: &[&str] = &[
    "cd", "ls", "dir", "pwd", "cls", "clear", "echo", "cat", "type", "more", "less", "head",
    "tail", "mkdir", "md", "rmdir", "rd", "rm", "del", "cp", "copy", "mv", "move", "touch",
    "ni", "gi", "gci", " sl ", "set-location", "get-childitem", "get-content", "get-process",
    "stop-process", "select-string", "where", "which", "whoami", "hostname", "ipconfig",
    "ifconfig", "ping", "tracert", "netstat", "nslookup", "curl", "wget", "ssh", "scp", "sftp",
    "tar", "zip", "unzip", "git", "gh", "cargo", "rustc", "rustup", "npm", "npx", "pnpm", "yarn",
    "bun", "node", "deno", "python", "python3", "py", "pip", "pip3", "uv", "conda", "poetry",
    "go", "gofmt", "java", "javac", "mvn", "gradle", "dotnet", "cmake", "make", "ninja", "gcc",
    "clang", "cl", "docker", "docker-compose", "kubectl", "helm", "terraform", "ansible", "az",
    "aws", "gcloud", "aliyun", "vi", "vim", "nvim", "nano", "code", "notepad", "explorer",
    "start", "tasklist", "taskkill", "ps", "top", "htop", "df", "du", "free", "uname", "chmod",
    "chown", "sudo", "apt", "apt-get", "yum", "dnf", "pacman", "brew", "winget", "scoop", "choco",
    "wmux", "tmux", "wsl", "powershell", "pwsh", "cmd", "bash", "sh", "zsh", "exit",
];

/// Classifies an input line into either a direct shell command or an AI intent query.
pub fn classify_agent_input(raw: &str, force_ai: bool) -> Option<InputRoute> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if force_ai {
        return Some(InputRoute::AiIntentQuery(trimmed.to_string()));
    }
    if let Some(stripped) = trimmed
        .strip_prefix("# ")
        .or_else(|| trimmed.strip_prefix('?'))
        .or_else(|| trimmed.strip_prefix('？'))
        .or_else(|| trimmed.strip_prefix("@ai "))
    {
        let q = stripped.trim();
        if !q.is_empty() {
            return Some(InputRoute::AiIntentQuery(q.to_string()));
        }
    }

    let first_token = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_known_cmd = KNOWN_SHELL_COMMANDS.contains(&first_token.as_str())
        || first_token.starts_with("./")
        || first_token.starts_with(".\\")
        || first_token.starts_with("~/")
        || first_token.starts_with('$')
        || first_token.ends_with(".exe")
        || first_token.ends_with(".ps1")
        || first_token.ends_with(".cmd")
        || first_token.ends_with(".bat")
        || first_token.ends_with(".sh")
        || (first_token.len() == 2 && first_token.ends_with(':'));

    let has_cjk = trimmed.chars().any(is_cjk_char);
    if has_cjk && !is_known_cmd {
        return Some(InputRoute::AiIntentQuery(trimmed.to_string()));
    }
    if trimmed.ends_with('?') || trimmed.ends_with('？') {
        return Some(InputRoute::AiIntentQuery(trimmed.to_string()));
    }
    if is_known_cmd {
        return Some(InputRoute::DirectShellCommand(trimmed.to_string()));
    }

    if !has_cjk
        && (trimmed.contains('|')
            || trimmed.contains("&&")
            || trimmed.contains(">>")
            || trimmed.contains(" --"))
    {
        return Some(InputRoute::DirectShellCommand(trimmed.to_string()));
    }

    Some(InputRoute::AiIntentQuery(trimmed.to_string()))
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3000..=0x303F | 0xFF00..=0xFFEF
    )
}

/// Evaluates intrinsic command risk regardless of what the LLM reported so destructive commands
/// are always flagged for explicit user caution.
pub fn assess_command_risk(command: &str, model_reported: RiskLevel) -> RiskLevel {
    let lower = command.to_ascii_lowercase();
    let destructive_patterns = [
        "rm -rf",
        "rm -fr",
        "remove-item ",
        "del /s",
        "del /f",
        "rd /s",
        "rmdir /s",
        "format ",
        "format-volume",
        "clear-disk",
        "stop-computer",
        "restart-computer",
        "shutdown ",
        "git reset --hard",
        "git clean -fd",
        "git push --force",
        "git push -f",
        "drop table",
        "drop database",
        "truncate table",
        "mkfs",
        "dd if=",
    ];
    if destructive_patterns.iter().any(|p| lower.contains(p)) {
        return RiskLevel::Destructive;
    }
    let caution_patterns = [
        "taskkill",
        "stop-process",
        "kill -9",
        "pkill",
        "chmod -r",
        "chown -r",
        "reg delete",
        "sc delete",
    ];
    if caution_patterns.iter().any(|p| lower.contains(p)) && model_reported == RiskLevel::Safe {
        return RiskLevel::Caution;
    }
    model_reported
}

/// Strict allowlist-based classifier for autonomous tool execution (`run_command`).
/// Only verified read-only inspection commands without file redirection return `RiskLevel::Safe`;
/// mutating or unrecognized commands return `Caution` or `Destructive`.
pub fn classify_shell_command_risk(command: &str) -> RiskLevel {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return RiskLevel::Caution;
    }
    if assess_command_risk(trimmed, RiskLevel::Safe) == RiskLevel::Destructive {
        return RiskLevel::Destructive;
    }

    let lower = trimmed.to_ascii_lowercase();
    // Output redirection or PowerShell write cmdlets always require user confirmation.
    let write_redirects = [
        ">",
        "out-file",
        "set-content",
        "add-content",
        "tee-object",
        "new-item",
        "copy-item",
        "move-item",
        "rename-item",
        "clear-content",
        "invoke-webrequest",
        "invoke-restmethod",
        "start-process",
    ];
    if write_redirects.iter().any(|w| lower.contains(w)) {
        return RiskLevel::Caution;
    }

    // Split compound pipelines/chains and verify every segment is read-only.
    let segments: Vec<&str> = trimmed
        .split(['|', ';', '\n', '\r'])
        .flat_map(|s| s.split("&&"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    if segments.is_empty() {
        return RiskLevel::Caution;
    }

    for seg in segments {
        if !is_readonly_command_segment(seg) {
            return RiskLevel::Caution;
        }
    }

    RiskLevel::Safe
}

fn is_readonly_command_segment(seg: &str) -> bool {
    let tokens: Vec<&str> = seg.split_whitespace().collect();
    let Some(&first) = tokens.first() else {
        return false;
    };
    let cmd = first.to_ascii_lowercase();

    const PURE_READONLY_CMDS: &[&str] = &[
        "pwd",
        "get-location",
        "gl",
        "ls",
        "dir",
        "get-childitem",
        "gci",
        "cat",
        "type",
        "get-content",
        "gc",
        "head",
        "tail",
        "more",
        "where",
        "where.exe",
        "which",
        "get-command",
        "gcm",
        "select-string",
        "sls",
        "select-object",
        "select",
        "where-object",
        "measure-object",
        "sort-object",
        "format-table",
        "ft",
        "format-list",
        "fl",
        "findstr",
        "grep",
        "rg",
        "echo",
        "write-output",
        "whoami",
        "hostname",
        "uname",
        "ver",
        "systeminfo",
        "ipconfig",
        "ifconfig",
        "netstat",
        "get-nettcpconnection",
        "ping",
        "nslookup",
        "ps",
        "get-process",
        "gps",
        "tasklist",
        "df",
        "du",
        "free",
        "test-path",
        "resolve-path",
        "get-item",
    ];

    if PURE_READONLY_CMDS.contains(&cmd.as_str()) {
        // `ping -t` on Windows runs indefinitely; treat endless ping as Caution.
        if cmd == "ping" && tokens[1..].iter().any(|t| t.eq_ignore_ascii_case("-t")) {
            return false;
        }
        return true;
    }

    let sub = tokens.get(1).map(|s| s.to_ascii_lowercase());
    match cmd.as_str() {
        "git" => is_readonly_git_command(&tokens[1..]),
        "cargo" => matches!(
            sub.as_deref(),
            Some("--version" | "-v" | "version" | "check" | "clippy" | "metadata" | "tree")
        ),
        "rustc" | "rustup" | "node" | "python" | "python3" | "py" | "go" | "java" | "dotnet" => {
            tokens.len() == 2
                && matches!(
                    sub.as_deref(),
                    Some("--version" | "-v" | "version" | "--info")
                )
        }
        "npm" | "pnpm" | "yarn" => {
            matches!(sub.as_deref(), Some("-v" | "--version" | "list" | "ls"))
        }
        "pip" | "pip3" => matches!(sub.as_deref(), Some("--version" | "-v" | "list" | "show")),
        "wmux" => matches!(
            sub.as_deref(),
            Some("version" | "--version")
        ) || (sub.as_deref() == Some("daemon")
            && tokens.get(2).map(|s| s.to_ascii_lowercase()).as_deref() == Some("status")),
        _ => false,
    }
}

/// Evaluates whether a `git ...` invocation is strictly read-only, supporting safe global
/// options like `--no-optional-locks`, `--no-pager`, `-P`, `-C <dir>`, `--git-dir`, and `--work-tree`.
fn is_readonly_git_command(args: &[&str]) -> bool {
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i];
        if matches!(
            arg,
            "--no-optional-locks" | "--no-pager" | "-p" | "--paginate" | "-P" | "--bare"
        ) {
            i += 1;
            continue;
        }
        if arg.starts_with("--git-dir=")
            || arg.starts_with("--work-tree=")
            || arg.starts_with("--namespace=")
        {
            i += 1;
            continue;
        }
        if matches!(arg, "-C" | "--git-dir" | "--work-tree" | "--namespace") {
            if i + 1 >= args.len() {
                return false;
            }
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            // Reject unknown global flags (such as `-c` which can override hooks/pager/aliases).
            return false;
        }
        break;
    }

    let Some(sub) = args.get(i).map(|s| s.to_ascii_lowercase()) else {
        return false;
    };
    let rest = &args[i + 1..];

    match sub.as_str() {
        "status" | "log" | "diff" | "show" | "rev-parse" | "describe" | "ls-files" | "rev-list" => {
            true
        }
        "symbolic-ref" => {
            !rest.iter().any(|a| *a == "-d" || *a == "--delete")
                && rest.iter().filter(|a| !a.starts_with('-')).count() <= 1
        }
        "branch" => rest.iter().all(|arg| {
            matches!(
                *arg,
                "-a" | "--all"
                    | "-r"
                    | "--remotes"
                    | "-v"
                    | "-vv"
                    | "--list"
                    | "--show-current"
                    | "--contains"
                    | "--no-color"
            )
        }),
        "remote" => {
            rest.is_empty()
                || (rest.len() == 1 && matches!(rest[0], "-v" | "--verbose"))
                || (rest.len() == 2 && rest[0] == "show")
        }
        "worktree" => {
            rest.first().copied() == Some("list")
                && rest[1..]
                    .iter()
                    .all(|a| matches!(*a, "--porcelain" | "-v" | "--verbose"))
        }
        "config" => {
            let has_read = rest
                .iter()
                .any(|a| matches!(*a, "--get" | "--get-all" | "--list" | "-l"));
            let has_write = rest.iter().any(|a| {
                matches!(
                    *a,
                    "--unset"
                        | "--unset-all"
                        | "--replace-all"
                        | "--add"
                        | "--edit"
                        | "-e"
                        | "--remove-section"
                        | "--rename-section"
                )
            });
            has_read && !has_write
        }
        _ => false,
    }
}

/// Splits an assistant Markdown message into prose blocks and fenced code blocks for rich UI rendering.
pub fn split_markdown_segments(text: &str) -> Vec<MarkdownSegment> {
    let mut segments = Vec::new();
    let mut rest = text;

    while let Some(fence_idx) = rest.find("```") {
        let before = rest[..fence_idx].trim();
        if !before.is_empty() {
            segments.push(MarkdownSegment::Prose(before.to_string()));
        }
        let after_open = &rest[fence_idx + 3..];
        let Some(nl_idx) = after_open.find('\n') else {
            let tail = rest[fence_idx..].trim();
            if !tail.is_empty() {
                segments.push(MarkdownSegment::Prose(tail.to_string()));
            }
            return segments;
        };
        let lang = after_open[..nl_idx].trim().to_string();
        let body_and_rest = &after_open[nl_idx + 1..];
        if let Some(close_idx) = body_and_rest.find("```") {
            let code = body_and_rest[..close_idx].trim_end().to_string();
            if !code.is_empty() {
                segments.push(MarkdownSegment::CodeBlock {
                    language: lang,
                    code,
                });
            }
            rest = &body_and_rest[close_idx + 3..];
        } else {
            // Unclosed code fence (e.g. still streaming in real time).
            let code = body_and_rest.trim_end().to_string();
            segments.push(MarkdownSegment::CodeBlock {
                language: lang,
                code,
            });
            return segments;
        }
    }

    let trailing = rest.trim();
    if !trailing.is_empty() {
        segments.push(MarkdownSegment::Prose(trailing.to_string()));
    }
    segments
}

/// Extracts plain visible lines from a terminal screen snapshot for AI context and error detection.
pub fn extract_screen_text(rows_data: &[Vec<TerminalCell>], max_lines: usize) -> String {
    let mut lines: Vec<String> = rows_data
        .iter()
        .map(|row| {
            let mut s = String::with_capacity(row.len());
            for cell in row {
                if cell.flags.wide_spacer {
                    continue;
                }
                let ch = if cell.ch == '\0' { ' ' } else { cell.ch };
                s.push(ch);
            }
            s.trim_end().to_string()
        })
        .collect();

    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    if lines.len() > max_lines {
        let start = lines.len() - max_lines;
        lines.drain(..start);
    }
    lines.join("\n")
}

/// Scans recent visible terminal output for command errors (matching the `💡` indicator).
pub fn detect_terminal_error(
    rows_data: &[Vec<TerminalCell>],
    agent_status: AgentStatus,
) -> Option<DetectedTerminalError> {
    let text = extract_screen_text(rows_data, 20);
    if text.trim().is_empty() {
        return None;
    }
    let non_empty: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if non_empty.is_empty() {
        return None;
    }

    let error_markers = [
        "CommandNotFoundException",
        "无法将“",
        "is not recognized as the name of a cmdlet",
        "is not recognized as an internal or external command",
        "不是内部或外部命令",
        "command not found",
        "Command '",
        "invalid option",
        "unrecognized option",
        "No such file or directory",
        "Permission denied",
        "ParserError",
        "ParameterBindingException",
        "error[E",
        "fatal:",
        "npm ERR!",
        "Traceback (most recent call last)",
    ];

    let tail_window = if non_empty.len() > 8 {
        &non_empty[non_empty.len() - 8..]
    } else {
        &non_empty[..]
    };

    for line in tail_window.iter().rev() {
        if error_markers.iter().any(|m| line.contains(m)) {
            let summary: String = line.chars().take(64).collect();
            return Some(DetectedTerminalError {
                summary_line: summary,
                context_snippet: text,
            });
        }
    }

    if agent_status == AgentStatus::Error
        && let Some(last) = tail_window.last()
    {
        let summary: String = last.chars().take(64).collect();
        return Some(DetectedTerminalError {
            summary_line: summary,
            context_snippet: text,
        });
    }

    None
}
