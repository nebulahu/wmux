use crate::client::DaemonClient;
use crate::context_menu::{
    install_context_menu, is_context_menu_installed, resolve_wmux_gui_exe, uninstall_context_menu,
};
use crate::project_config::{
    LoadedProjectConfig, TrustedProjectsStore, execute_project_plan,
};
use crate::self_update::{check_latest_github_release, perform_self_update};
use crate::user_path::{install_user_path, is_user_path_installed, uninstall_user_path};
use crate::worktree::{
    create_git_worktree, inspect_linked_worktree, remove_git_worktree_with_retry,
};
use anyhow::{Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use wmux_protocol::ipc::{ClientKind, ClientRequest, ServerResponse};
use wmux_protocol::layout::SplitAxis;
use wmux_protocol::model::{AgentStatus, PaneId, TabId, WorkspaceId};

#[derive(Debug, Parser)]
#[command(name = "wmux", about = "Windows native GPU terminal workbench with tmux-style persistence")]
struct Cli {
    /// Emit structured JSON responses for automation & AI agents.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    Workspace {
        #[command(subcommand)]
        cmd: WorkspaceCmd,
    },
    Tab {
        #[command(subcommand)]
        cmd: TabCmd,
    },
    Pane {
        #[command(subcommand)]
        cmd: PaneCmd,
    },
    /// Send raw text/keys to a pane.
    Send {
        #[arg(long)]
        pane: Option<String>,
        text: String,
        #[arg(long)]
        enter: bool,
    },
    /// Capture visible/scrollback text from a pane.
    Capture {
        #[arg(long)]
        pane: Option<String>,
        #[arg(long)]
        lines: Option<usize>,
    },
    /// Report AI Agent status for the current or target pane.
    Status {
        #[arg(long)]
        pane: Option<String>,
        #[arg(long, value_enum)]
        state: CliAgentState,
        #[arg(long)]
        message: Option<String>,
    },
    /// Send a workspace notification (highlights sidebar & triggers Windows Toast when unfocused).
    Notify {
        #[arg(long)]
        pane: Option<String>,
        #[arg(long, default_value = "wmux")]
        title: String,
        #[arg(long)]
        body: String,
        #[arg(long, value_enum)]
        state: Option<CliAgentState>,
    },
    /// Open a file in the built-in wmux code editor (also invoked by `vi` / `vim` shims).
    Edit {
        #[arg(long)]
        pane: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Open a directory in wmux (merges into existing window with a new Tab + Workspace).
    Open {
        /// Target directory (defaults to current working directory).
        path: Option<String>,
        #[arg(long)]
        shell: Option<String>,
    },
    /// Orchestrate a project workspace from `.wmux.toml` (with SHA-256 trust verification).
    Up {
        /// Project directory containing `.wmux.toml` (defaults to current working directory).
        path: Option<String>,
        /// Explicitly trust this `.wmux.toml` hash and execute its startup_command entries.
        #[arg(long)]
        trust: bool,
        /// Trust `.wmux.toml` only if its SHA-256 hex matches this exact hash (TOCTOU-safe).
        #[arg(long, value_name = "SHA256")]
        trust_hash: Option<String>,
        /// Build only the pane split skeleton without running any startup_command entries.
        #[arg(long)]
        no_run: bool,
        #[arg(long)]
        shell: Option<String>,
    },
    /// Manage Windows File Explorer right-click ("Open in wmux") integration.
    ContextMenu {
        #[command(subcommand)]
        cmd: ContextMenuCmd,
    },
    /// Idempotently add or remove wmux's directory in per-user PATH (`HKCU\Environment\Path`, no UAC).
    SetupPath {
        /// Remove wmux's directory from user PATH instead of adding it.
        #[arg(long, conflicts_with = "status")]
        uninstall: bool,
        /// Check whether wmux's directory is currently present in user PATH.
        #[arg(long)]
        status: bool,
    },
    /// Check for and install the latest wmux release in-place (with strict SHA-256 verification).
    Update {
        /// Only check if a newer release is available without downloading or installing.
        #[arg(long)]
        check: bool,
    },
    Daemon {
        #[command(subcommand)]
        cmd: DaemonCmd,
    },
    /// Compatibility shim for common tmux subcommands.
    Tmux {
        #[command(subcommand)]
        cmd: TmuxCmd,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliAgentState {
    Idle,
    Running,
    Waiting,
    Completed,
    Error,
}

impl From<CliAgentState> for AgentStatus {
    fn from(value: CliAgentState) -> Self {
        match value {
            CliAgentState::Idle => AgentStatus::Idle,
            CliAgentState::Running => AgentStatus::Running,
            CliAgentState::Waiting => AgentStatus::WaitingInput,
            CliAgentState::Completed => AgentStatus::Completed,
            CliAgentState::Error => AgentStatus::Error,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SplitDirectionArg {
    Right,
    Down,
    Horizontal,
    Vertical,
}

impl From<SplitDirectionArg> for SplitAxis {
    fn from(value: SplitDirectionArg) -> Self {
        match value {
            SplitDirectionArg::Right | SplitDirectionArg::Horizontal => SplitAxis::Horizontal,
            SplitDirectionArg::Down | SplitDirectionArg::Vertical => SplitAxis::Vertical,
        }
    }
}

#[derive(Debug, Subcommand)]
enum WorkspaceCmd {
    List,
    New {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        shell: Option<String>,
        /// Create a sibling Git Worktree for the given branch name and open a workspace in it.
        #[arg(long)]
        worktree: Option<String>,
        /// Optional base branch/commit when creating a new Git Worktree branch.
        #[arg(long)]
        base: Option<String>,
    },
    Rename {
        id: String,
        name: String,
    },
    Focus {
        id: String,
    },
    Close {
        id: String,
        /// Also run `git worktree remove` if this workspace points to a clean linked Git Worktree.
        #[arg(long)]
        remove_worktree: bool,
        /// Force removal even if the linked Git Worktree has uncommitted changes.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
enum TabCmd {
    List,
    New {
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        shell: Option<String>,
    },
    Close {
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum PaneCmd {
    List,
    Split {
        #[arg(long)]
        pane: Option<String>,
        #[arg(long, value_enum, default_value = "right")]
        direction: SplitDirectionArg,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        shell: Option<String>,
    },
    Close {
        pane: Option<String>,
    },
    Focus {
        pane: String,
    },
    Zoom {
        #[arg(long)]
        tab: String,
        #[arg(long)]
        pane: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCmd {
    Status,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum ContextMenuCmd {
    /// Register "Open in wmux" in Windows File Explorer context menu (current user, no UAC).
    Install,
    /// Remove "Open in wmux" from Windows File Explorer context menu.
    Uninstall,
    /// Check whether Explorer context menu integration is currently installed.
    Status,
}

#[derive(Debug, Subcommand)]
enum TmuxCmd {
    #[command(name = "new-session", alias = "new")]
    NewSession {
        #[arg(short = 's')]
        name: Option<String>,
        #[arg(short = 'c')]
        cwd: Option<String>,
    },
    #[command(name = "list-sessions", alias = "ls")]
    ListSessions,
    #[command(name = "kill-session")]
    KillSession {
        #[arg(short = 't')]
        target: String,
    },
    #[command(name = "new-window", alias = "neww")]
    NewWindow {
        #[arg(short = 't')]
        target: Option<String>,
        #[arg(short = 'n')]
        title: Option<String>,
        #[arg(short = 'c')]
        cwd: Option<String>,
    },
    #[command(name = "split-window", alias = "splitw", disable_help_flag = true)]
    SplitWindow {
        #[arg(short = 'h')]
        horizontal: bool,
        #[arg(short = 'v')]
        vertical: bool,
        #[arg(short = 't')]
        target: Option<String>,
        #[arg(short = 'c')]
        cwd: Option<String>,
    },
    #[command(name = "list-panes", alias = "lsp")]
    ListPanes,
    #[command(name = "send-keys", alias = "send")]
    SendKeys {
        #[arg(short = 't')]
        target: Option<String>,
        keys: Vec<String>,
    },
    #[command(name = "capture-pane", alias = "capturep")]
    CapturePane {
        #[arg(short = 't')]
        target: Option<String>,
        #[arg(short = 'p')]
        print: bool,
        #[arg(short = 'S', allow_hyphen_values = true)]
        start_line: Option<i64>,
    },
    #[command(name = "kill-pane", alias = "killp")]
    KillPane {
        #[arg(short = 't')]
        target: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum CliAction {
    Direct(ClientRequest),
    ListWorkspaces,
    ListTabs,
    ListPanes,
    TmuxNewWindow {
        workspace_target: Option<String>,
        title: Option<String>,
        cwd: Option<String>,
    },
    TmuxKillSession {
        target: String,
    },
    OpenDirectory {
        cwd: String,
        shell: Option<String>,
    },
    ProjectUp {
        dir: String,
        trust: bool,
        trust_hash: Option<String>,
        no_run: bool,
        shell: Option<String>,
    },
    CreateWorktreeWorkspace {
        name: Option<String>,
        repo_dir: String,
        branch: String,
        base_ref: Option<String>,
        shell: Option<String>,
    },
    CloseWorktreeWorkspace {
        workspace_id: WorkspaceId,
        force: bool,
    },
    ContextMenu(ContextMenuCmd),
    SetupPath {
        uninstall: bool,
        status: bool,
    },
    SelfUpdate {
        check: bool,
    },
    StopDaemon,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CliInvocation {
    pub json: bool,
    pub action: CliAction,
}

impl CliInvocation {
    pub fn into_direct_request(self) -> Option<ClientRequest> {
        match self.action {
            CliAction::Direct(req) => Some(req),
            _ => None,
        }
    }
}

fn resolve_pane(explicit: Option<String>, env_pane: Option<PaneId>) -> Result<PaneId> {
    if let Some(raw) = explicit {
        return Ok(PaneId::parse(&raw)?);
    }
    if let Some(id) = env_pane {
        return Ok(id);
    }
    bail!("missing target pane id (pass --pane/-t or run inside a wmux pane)")
}

fn parse_edit_target_args(args: &[String]) -> Result<(String, Option<usize>)> {
    let mut line: Option<usize> = None;
    let mut file_arg: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let token = args[i].as_str();
        if let Some(num_str) = token.strip_prefix('+')
            && let Ok(parsed) = num_str.parse::<usize>()
        {
            line = Some(parsed.max(1));
            i += 1;
            continue;
        }
        if (token == "-l" || token == "--line") && i + 1 < args.len() {
            if let Ok(parsed) = args[i + 1].parse::<usize>() {
                line = Some(parsed.max(1));
            }
            i += 2;
            continue;
        }
        if token.starts_with('-') && token.len() > 1 {
            // Ignore common vi/vim flags like `-R`, `-u`, etc.
            i += 1;
            continue;
        }
        if file_arg.is_none() {
            file_arg = Some(token.to_string());
        }
        i += 1;
    }

    let raw = file_arg.ok_or_else(|| anyhow::anyhow!("missing file path (usage: vi [+line] <file>)"))?;
    if line.is_none()
        && let Some((prefix, suffix)) = raw.rsplit_once(':')
        && !prefix.is_empty()
        && !suffix.is_empty()
        && suffix.chars().all(|c| c.is_ascii_digit())
        && let Ok(parsed) = suffix.parse::<usize>()
    {
        return Ok((prefix.to_string(), Some(parsed.max(1))));
    }

    Ok((raw, line))
}

fn resolve_editor_path(raw: &str) -> String {
    let p = std::path::Path::new(raw);
    if p.is_absolute() {
        return raw.to_string();
    }
    if let Ok(cwd) = std::env::current_dir() {
        cwd.join(p).to_string_lossy().into_owned()
    } else {
        raw.to_string()
    }
}

pub fn resolve_open_directory_arg(raw: &str) -> String {
    let mut s = raw.trim().trim_matches('"').trim().to_string();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        s = stripped.to_string();
    }
    while s.ends_with(r"\.") || s.ends_with("/.") {
        s.truncate(s.len() - 2);
    }
    if s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':' {
        s.push('\\');
    } else if s.len() > 3 {
        s = s.trim_end_matches(['\\', '/']).to_string();
    }
    if s.is_empty() || s == "." {
        return std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".to_string());
    }
    let p = std::path::Path::new(&s);
    let candidate = if p.is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        cwd.join(p)
    } else {
        p.to_path_buf()
    };
    if let Ok(canon) = std::fs::canonicalize(&candidate) {
        let canon_str = canon.to_string_lossy();
        return canon_str
            .strip_prefix(r"\\?\")
            .unwrap_or(&canon_str)
            .to_string();
    }
    candidate.to_string_lossy().into_owned()
}

fn translate_tmux_keys(keys: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for (idx, token) in keys.iter().enumerate() {
        match token.as_str() {
            "Enter" | "C-m" => out.push(b'\r'),
            "C-c" => out.push(0x03),
            "C-d" => out.push(0x04),
            "Escape" => out.push(0x1b),
            "Tab" => out.push(b'\t'),
            "Space" => out.push(b' '),
            other => {
                if idx > 0
                    && !matches!(
                        keys[idx - 1].as_str(),
                        "Enter" | "C-m" | "C-c" | "C-d" | "Escape" | "Tab" | "Space"
                    )
                {
                    out.push(b' ');
                }
                out.extend_from_slice(other.as_bytes());
            }
        }
    }
    out
}

pub fn parse_args<I, T>(args: I, env_pane: Option<PaneId>) -> Result<CliInvocation>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = Cli::try_parse_from(args)?;
    let action = match cli.command {
        Command::Workspace { cmd } => match cmd {
            WorkspaceCmd::List => CliAction::ListWorkspaces,
            WorkspaceCmd::New {
                name,
                cwd,
                shell,
                worktree,
                base,
            } => {
                if let Some(branch) = worktree {
                    let repo_dir = cwd
                        .map(|p| resolve_open_directory_arg(&p))
                        .unwrap_or_else(|| resolve_open_directory_arg("."));
                    CliAction::CreateWorktreeWorkspace {
                        name,
                        repo_dir,
                        branch,
                        base_ref: base,
                        shell,
                    }
                } else {
                    CliAction::Direct(ClientRequest::CreateWorkspace {
                        name,
                        cwd,
                        shell_profile_id: shell,
                    })
                }
            }
            WorkspaceCmd::Rename { id, name } => {
                CliAction::Direct(ClientRequest::RenameWorkspace {
                    workspace_id: WorkspaceId::parse(&id)?,
                    name,
                })
            }
            WorkspaceCmd::Focus { id } => CliAction::Direct(ClientRequest::FocusWorkspace {
                workspace_id: WorkspaceId::parse(&id)?,
            }),
            WorkspaceCmd::Close {
                id,
                remove_worktree,
                force,
            } => {
                let workspace_id = WorkspaceId::parse(&id)?;
                if remove_worktree {
                    CliAction::CloseWorktreeWorkspace {
                        workspace_id,
                        force,
                    }
                } else {
                    CliAction::Direct(ClientRequest::CloseWorkspace { workspace_id })
                }
            }
        },
        Command::Tab { cmd } => match cmd {
            TabCmd::List => CliAction::ListTabs,
            TabCmd::New {
                workspace,
                title,
                cwd,
                shell,
            } => CliAction::Direct(ClientRequest::CreateTab {
                workspace_id: match workspace {
                    Some(raw) => Some(WorkspaceId::parse(&raw)?),
                    None => None,
                },
                title,
                cwd,
                shell_profile_id: shell,
            }),
            TabCmd::Close { id } => CliAction::Direct(ClientRequest::CloseTab {
                tab_id: TabId::parse(&id)?,
            }),
        },
        Command::Pane { cmd } => match cmd {
            PaneCmd::List => CliAction::ListPanes,
            PaneCmd::Split {
                pane,
                direction,
                cwd,
                shell,
            } => CliAction::Direct(ClientRequest::SplitPane {
                pane_id: resolve_pane(pane, env_pane)?,
                axis: direction.into(),
                cwd,
                shell_profile_id: shell,
            }),
            PaneCmd::Close { pane } => CliAction::Direct(ClientRequest::ClosePane {
                pane_id: resolve_pane(pane, env_pane)?,
            }),
            PaneCmd::Focus { pane } => CliAction::Direct(ClientRequest::FocusPane {
                pane_id: PaneId::parse(&pane)?,
            }),
            PaneCmd::Zoom { tab, pane } => CliAction::Direct(ClientRequest::ToggleZoom {
                tab_id: TabId::parse(&tab)?,
                pane_id: resolve_pane(pane, env_pane)?,
            }),
        },
        Command::Send { pane, text, enter } => {
            let mut data = text.into_bytes();
            if enter {
                data.push(b'\r');
            }
            CliAction::Direct(ClientRequest::SendInput {
                pane_id: resolve_pane(pane, env_pane)?,
                data,
            })
        }
        Command::Capture { pane, lines } => CliAction::Direct(ClientRequest::CapturePane {
            pane_id: resolve_pane(pane, env_pane)?,
            lines,
        }),
        Command::Status {
            pane,
            state,
            message,
        } => CliAction::Direct(ClientRequest::SetAgentStatus {
            pane_id: resolve_pane(pane, env_pane)?,
            status: state.into(),
            message,
        }),
        Command::Notify {
            pane,
            title,
            body,
            state,
        } => {
            let resolved = match pane {
                Some(raw) => Some(PaneId::parse(&raw)?),
                None => env_pane,
            };
            CliAction::Direct(ClientRequest::Notify {
                pane_id: resolved,
                title,
                body,
                status: state.map(Into::into),
            })
        }
        Command::Edit { pane, args } => {
            let resolved_pane = match pane {
                Some(raw) => Some(PaneId::parse(&raw)?),
                None => env_pane,
            };
            let (raw_path, line) = parse_edit_target_args(&args)?;
            let path = resolve_editor_path(&raw_path);
            CliAction::Direct(ClientRequest::OpenEditor {
                pane_id: resolved_pane,
                path,
                line,
            })
        }
        Command::Open { path, shell } => {
            let raw = path.unwrap_or_else(|| ".".to_string());
            let cwd = resolve_open_directory_arg(&raw);
            CliAction::OpenDirectory { cwd, shell }
        }
        Command::Up {
            path,
            trust,
            trust_hash,
            no_run,
            shell,
        } => {
            let raw = path.unwrap_or_else(|| ".".to_string());
            let dir = resolve_open_directory_arg(&raw);
            CliAction::ProjectUp {
                dir,
                trust,
                trust_hash,
                no_run,
                shell,
            }
        }
        Command::ContextMenu { cmd } => CliAction::ContextMenu(cmd),
        Command::SetupPath { uninstall, status } => CliAction::SetupPath { uninstall, status },
        Command::Update { check } => CliAction::SelfUpdate { check },
        Command::Daemon { cmd } => match cmd {
            DaemonCmd::Status => CliAction::Direct(ClientRequest::DaemonStatus),
            DaemonCmd::Stop => CliAction::StopDaemon,
        },
        Command::Tmux { cmd } => match cmd {
            TmuxCmd::NewSession { name, cwd } => {
                CliAction::Direct(ClientRequest::CreateWorkspace {
                    name,
                    cwd,
                    shell_profile_id: None,
                })
            }
            TmuxCmd::ListSessions => CliAction::ListWorkspaces,
            TmuxCmd::KillSession { target } => CliAction::TmuxKillSession { target },
            TmuxCmd::NewWindow { target, title, cwd } => CliAction::TmuxNewWindow {
                workspace_target: target,
                title,
                cwd,
            },
            TmuxCmd::SplitWindow {
                horizontal,
                vertical,
                target,
                cwd,
            } => {
                let axis = if horizontal && !vertical {
                    SplitAxis::Horizontal
                } else {
                    SplitAxis::Vertical
                };
                CliAction::Direct(ClientRequest::SplitPane {
                    pane_id: resolve_pane(target, env_pane)?,
                    axis,
                    cwd,
                    shell_profile_id: None,
                })
            }
            TmuxCmd::ListPanes => CliAction::ListPanes,
            TmuxCmd::SendKeys { target, keys } => CliAction::Direct(ClientRequest::SendInput {
                pane_id: resolve_pane(target, env_pane)?,
                data: translate_tmux_keys(&keys),
            }),
            TmuxCmd::CapturePane {
                target,
                print: _,
                start_line,
            } => {
                let lines = start_line.map(|n| n.unsigned_abs() as usize);
                CliAction::Direct(ClientRequest::CapturePane {
                    pane_id: resolve_pane(target, env_pane)?,
                    lines,
                })
            }
            TmuxCmd::KillPane { target } => CliAction::Direct(ClientRequest::ClosePane {
                pane_id: resolve_pane(target, env_pane)?,
            }),
        },
    };

    Ok(CliInvocation {
        json: cli.json,
        action,
    })
}

pub async fn run_cli(args: Vec<String>) -> Result<String> {
    let env_pane = std::env::var("WMUX_PANE_ID")
        .ok()
        .and_then(|s| PaneId::parse(&s).ok());
    let inv = parse_args(&args, env_pane)?;

    if let CliAction::ContextMenu(cmd) = inv.action {
        return match cmd {
            ContextMenuCmd::Install => {
                let exe = install_context_menu(None)?;
                if inv.json {
                    Ok(serde_json::json!({
                        "installed": true,
                        "exe": exe.to_string_lossy()
                    })
                    .to_string())
                } else {
                    Ok(format!(
                        "Explorer right-click menu installed for {}",
                        exe.display()
                    ))
                }
            }
            ContextMenuCmd::Uninstall => {
                uninstall_context_menu()?;
                if inv.json {
                    Ok(serde_json::json!({ "installed": false }).to_string())
                } else {
                    Ok("Explorer right-click menu removed".to_string())
                }
            }
            ContextMenuCmd::Status => {
                let installed = is_context_menu_installed();
                if inv.json {
                    Ok(serde_json::json!({ "installed": installed }).to_string())
                } else if installed {
                    Ok("installed".to_string())
                } else {
                    Ok("not_installed".to_string())
                }
            }
        };
    }

    if let CliAction::SetupPath { uninstall, status } = inv.action {
        if status {
            let installed = is_user_path_installed(None);
            if inv.json {
                return Ok(serde_json::json!({ "installed": installed }).to_string());
            }
            return Ok(if installed {
                "installed".to_string()
            } else {
                "not_installed".to_string()
            });
        }
        if uninstall {
            let (dir, changed) = uninstall_user_path(None)?;
            if inv.json {
                return Ok(serde_json::json!({
                    "installed": false,
                    "changed": changed,
                    "dir": dir.to_string_lossy()
                })
                .to_string());
            }
            return Ok(if changed {
                format!("Removed {} from user PATH", dir.display())
            } else {
                format!("{} was not present in user PATH", dir.display())
            });
        }
        let (dir, changed) = install_user_path(None)?;
        if inv.json {
            return Ok(serde_json::json!({
                "installed": true,
                "changed": changed,
                "dir": dir.to_string_lossy()
            })
            .to_string());
        }
        return Ok(if changed {
            format!(
                "Added {} to user PATH (open a new terminal to use `wmux`)",
                dir.display()
            )
        } else {
            format!("{} is already in user PATH", dir.display())
        });
    }

    if let CliAction::SelfUpdate { check } = inv.action {
        let current = env!("CARGO_PKG_VERSION");
        if check {
            let latest = check_latest_github_release(current)?;
            if inv.json {
                return Ok(serde_json::json!({
                    "current_version": current,
                    "update_available": latest.is_some(),
                    "latest": latest,
                })
                .to_string());
            }
            return match latest {
                Some(info) => Ok(format!(
                    "Update available: v{current} -> {} ({})\nRun `wmux update` to download, verify SHA-256, and install.",
                    info.tag_name, info.html_url
                )),
                None => Ok(format!("wmux v{current} is already up to date.")),
            };
        }

        let Some(report) = perform_self_update(current, None)? else {
            if inv.json {
                return Ok(serde_json::json!({
                    "updated": false,
                    "current_version": current
                })
                .to_string());
            }
            return Ok(format!("wmux v{current} is already up to date."));
        };

        // Gracefully stop any running old background daemon so the next launch uses the new binary.
        if let Ok(client) = DaemonClient::connect_existing(None, ClientKind::Cli, false).await {
            let _ = client.request(ClientRequest::ShutdownDaemon).await;
        }

        if inv.json {
            return Ok(serde_json::to_string_pretty(&report)?);
        }
        return Ok(format!(
            "Updated wmux v{} -> {} at {} (SHA-256 verified: {}...)",
            report.previous_version,
            report.tag_name,
            report.installed_exe.display(),
            &report.sha256_hex[..12]
        ));
    }

    if matches!(inv.action, CliAction::StopDaemon) {
        let client = DaemonClient::connect_existing(None, ClientKind::Cli, false).await?;
        let resp = client.request(ClientRequest::ShutdownDaemon).await?;
        return format_response(resp, inv.json);
    }

    // Validate local config / trust gate / Git Worktree BEFORE spawning the daemon so
    // rejected or invalid invocations never leave a stray wmuxd process running.
    if let CliAction::ProjectUp {
        dir,
        trust,
        trust_hash,
        no_run,
        shell,
    } = inv.action
    {
        let dir_path = std::path::PathBuf::from(&dir);
        let Some(plan) = LoadedProjectConfig::load_from_dir(&dir_path)? else {
            bail!("目录 `{}` 下未找到 `.wmux.toml`", dir_path.display());
        };
        let previews = plan.startup_command_previews();
        let should_run = if !no_run && !previews.is_empty() {
            let mut store = TrustedProjectsStore::load_default()?;
            let already_trusted = store.is_trusted(&plan.project_root, &plan.sha256_hex);
            if !already_trusted {
                let hash_matched = if let Some(expected) = trust_hash.as_deref() {
                    let norm = expected.trim().to_ascii_lowercase();
                    if norm != plan.sha256_hex {
                        bail!(
                            "安全信任门禁：`--trust-hash` 不匹配（期望 `{norm}`，实际 `{}`）。`.wmux.toml` 可能已发生变化，请重新审查后再执行。",
                            plan.sha256_hex
                        );
                    }
                    true
                } else {
                    false
                };
                if trust || hash_matched {
                    store.trust(&plan.project_root, &plan.sha256_hex);
                    store.save_default()?;
                } else {
                    let preview: Vec<String> = previews
                        .iter()
                        .map(|item| {
                            let shell_note = item
                                .shell
                                .as_deref()
                                .map(|s| format!(" shell={s}"))
                                .unwrap_or_default();
                            format!(
                                "  - [{}] (cwd={}{shell_note}) {}",
                                item.label,
                                item.resolved_cwd.display(),
                                item.command
                            )
                        })
                        .collect();
                    bail!(
                        "安全信任门禁：`.wmux.toml`（SHA-256: {}）尚未获信任或已被修改。\n待执行命令：\n{}\n\n核对无误后请运行：\n  wmux up --trust-hash {}\n（或 `wmux up --trust` 信任并执行，`wmux up --no-run` 仅创建空分屏骨架）",
                        plan.sha256_hex,
                        preview.join("\n"),
                        plan.sha256_hex
                    );
                }
            }
            true
        } else {
            false
        };

        allow_foreground_handoff();
        let client = DaemonClient::connect_or_spawn(None, ClientKind::Cli, false).await?;
        let report = execute_project_plan(&client, &plan, should_run, shell).await?;
        if let Some(&first_pane) = report.pane_ids.first() {
            let _ = client
                .request(ClientRequest::FocusPane {
                    pane_id: first_pane,
                })
                .await;
            if !inv.json
                && std::env::var_os("WMUX_PANE_ID").is_none()
                && let Ok(ServerResponse::Status(st)) =
                    client.request(ClientRequest::DaemonStatus).await
                && st.connected_clients <= 1
            {
                let _ = spawn_detached_gui_for_pane(first_pane);
            }
        }
        if inv.json {
            return Ok(serde_json::to_string_pretty(&report)?);
        }
        return Ok(format!(
            "Workspace `{}` ({}) started with {} pane(s), {} startup command(s) executed.",
            report.workspace_name,
            report.workspace_id,
            report.pane_ids.len(),
            report.commands_executed
        ));
    }

    if let CliAction::CreateWorktreeWorkspace {
        name,
        repo_dir,
        branch,
        base_ref,
        shell,
    } = inv.action
    {
        let created =
            create_git_worktree(std::path::Path::new(&repo_dir), &branch, base_ref.as_deref())?;
        let ws_name = name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("wt:{}", created.branch));
        let client = DaemonClient::connect_or_spawn(None, ClientKind::Cli, false).await?;
        let resp = client
            .request(ClientRequest::CreateWorkspace {
                name: Some(ws_name),
                cwd: Some(created.worktree_path.to_string_lossy().into_owned()),
                shell_profile_id: shell,
            })
            .await?;
        return format_response(resp, inv.json);
    }

    let client = DaemonClient::connect_or_spawn(None, ClientKind::Cli, false).await?;
    let resp = match inv.action {
        CliAction::Direct(req) => client.request(req).await?,
        CliAction::ListWorkspaces => {
            let state = client.request(ClientRequest::GetState).await?;
            if inv.json {
                return format_response(state, true);
            }
            if let ServerResponse::State(s) = state {
                let mut lines = Vec::new();
                for ws in s.workspaces {
                    let active = if s.active_workspace == Some(ws.id) {
                        "*"
                    } else {
                        " "
                    };
                    let git = ws
                        .git
                        .map(|g| format!(" [{}{}]", g.branch, if g.dirty { "*" } else { "" }))
                        .unwrap_or_default();
                    lines.push(format!(
                        "{active} {}  {}  ({} tabs, {:?}){}",
                        ws.id,
                        ws.name,
                        ws.tabs.len(),
                        ws.agent_status,
                        git
                    ));
                }
                return Ok(lines.join("\n"));
            }
            state
        }
        CliAction::ListTabs => {
            let state = client.request(ClientRequest::GetState).await?;
            if inv.json {
                return format_response(state, true);
            }
            if let ServerResponse::State(s) = state {
                let mut lines = Vec::new();
                for tab in s.top_tabs {
                    let active = if s.active_top_tab == Some(tab.id) {
                        "*"
                    } else {
                        " "
                    };
                    lines.push(format!(
                        "{active} {}  {}  ({} workspaces)",
                        tab.id,
                        tab.title,
                        tab.workspace_ids.len()
                    ));
                }
                return Ok(lines.join("\n"));
            }
            state
        }
        CliAction::ListPanes => {
            let state = client.request(ClientRequest::GetState).await?;
            if inv.json {
                return format_response(state, true);
            }
            if let ServerResponse::State(s) = state {
                let mut lines = Vec::new();
                for p in s.panes {
                    lines.push(format!(
                        "{}  {}x{}  {:?}  {}  {}",
                        p.id,
                        p.cols,
                        p.rows,
                        p.lifecycle,
                        p.title,
                        p.cwd.unwrap_or_default()
                    ));
                }
                return Ok(lines.join("\n"));
            }
            state
        }
        CliAction::TmuxNewWindow {
            workspace_target,
            title,
            cwd,
        } => {
            let ws_id = resolve_workspace_target(&client, workspace_target).await?;
            client
                .request(ClientRequest::CreateTab {
                    workspace_id: Some(ws_id),
                    title,
                    cwd,
                    shell_profile_id: None,
                })
                .await?
        }
        CliAction::TmuxKillSession { target } => {
            let ws_id = resolve_workspace_target(&client, Some(target)).await?;
            client
                .request(ClientRequest::CloseWorkspace {
                    workspace_id: ws_id,
                })
                .await?
        }
        CliAction::OpenDirectory { cwd, shell } => {
            allow_foreground_handoff();
            let resp = client
                .request(ClientRequest::OpenDirectory {
                    cwd,
                    shell_profile_id: shell,
                })
                .await?;
            if let ServerResponse::DirectoryOpened {
                ref pane,
                gui_already_open,
                ..
            } = resp
                && !gui_already_open
            {
                let _ = spawn_detached_gui_for_pane(pane.id);
            }
            resp
        }
        CliAction::CloseWorktreeWorkspace {
            workspace_id,
            force,
        } => {
            let state = client.request(ClientRequest::GetState).await?;
            let ws_cwd = match state {
                ServerResponse::State(s) => s
                    .workspaces
                    .into_iter()
                    .find(|w| w.id == workspace_id)
                    .and_then(|w| w.cwd),
                _ => None,
            };
            let linked_wt = ws_cwd
                .as_deref()
                .and_then(|p| inspect_linked_worktree(std::path::Path::new(p)));
            if let Some(wt) = &linked_wt
                && wt.is_dirty
                && !force
            {
                bail!(
                    "Worktree `{}` 存在 {} 项未提交改动，已阻止删除（请先提交/清理，或使用普通 `wmux workspace close` 仅关闭终端，或加 `--force`）。",
                    wt.worktree_path.display(),
                    wt.dirty_entries.len()
                );
            }
            let resp = client
                .request(ClientRequest::CloseWorkspace { workspace_id })
                .await?;
            if let ServerResponse::Error { code, message } = &resp {
                bail!("[{code}] {message}");
            }
            if let Some(wt) = linked_wt {
                remove_git_worktree_with_retry(&wt, force, 2000)?;
            }
            resp
        }
        CliAction::ProjectUp { .. }
        | CliAction::CreateWorktreeWorkspace { .. }
        | CliAction::ContextMenu(_)
        | CliAction::SetupPath { .. }
        | CliAction::SelfUpdate { .. }
        | CliAction::StopDaemon => unreachable!(),
    };

    format_response(resp, inv.json)
}

async fn resolve_workspace_target(
    client: &DaemonClient,
    target: Option<String>,
) -> Result<WorkspaceId> {
    if let Some(raw) = &target
        && let Ok(id) = WorkspaceId::parse(raw)
    {
        return Ok(id);
    }
    let ServerResponse::State(state) = client.request(ClientRequest::GetState).await? else {
        bail!("failed to query daemon state");
    };
    if let Some(name) = target {
        if let Some(ws) = state.workspaces.iter().find(|w| w.name == name) {
            return Ok(ws.id);
        }
        bail!("workspace '{name}' not found");
    }
    state
        .active_workspace
        .or_else(|| state.workspaces.first().map(|w| w.id))
        .ok_or_else(|| anyhow::anyhow!("no active workspace"))
}

fn format_response(resp: ServerResponse, json: bool) -> Result<String> {
    if json {
        return Ok(serde_json::to_string_pretty(&resp)?);
    }
    match resp {
        ServerResponse::Ack => Ok("ok".to_string()),
        ServerResponse::Pong => Ok("pong".to_string()),
        ServerResponse::CapturedText { text, .. } => Ok(text),
        ServerResponse::WorkspaceCreated { workspace, pane } => Ok(format!(
            "workspace {} ({}) created with pane {}",
            workspace.id, workspace.name, pane.id
        )),
        ServerResponse::TabCreated { tab, pane } => {
            Ok(format!("tab {} ({}) created with pane {}", tab.id, tab.title, pane.id))
        }
        ServerResponse::DirectoryOpened {
            tab,
            workspace,
            pane,
            gui_already_open,
        } => Ok(format!(
            "opened directory in tab {} ({}) / workspace {} ({}) / pane {} (merged={gui_already_open})",
            tab.id, tab.title, workspace.id, workspace.name, pane.id
        )),
        ServerResponse::PaneCreated { pane } => Ok(format!("pane {} created", pane.id)),
        ServerResponse::Status(s) => Ok(format!(
            "wmuxd pid={} pipe={} workspaces={} running_panes={} dormant_panes={} clients={}",
            s.pid,
            s.pipe_name,
            s.workspace_count,
            s.running_pane_count,
            s.dormant_pane_count,
            s.connected_clients
        )),
        ServerResponse::Error { code, message } => bail!("[{code}] {message}"),
        other => Ok(serde_json::to_string_pretty(&other)?),
    }
}

#[cfg(windows)]
fn allow_foreground_handoff() {
    const ASFW_ANY: u32 = 0xFFFF_FFFF;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn AllowSetForegroundWindow(process_id: u32) -> i32;
    }
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
}

#[cfg(not(windows))]
fn allow_foreground_handoff() {}

fn spawn_detached_gui_for_pane(pane_id: PaneId) -> Result<()> {
    let exe = resolve_wmux_gui_exe()?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(["--focus-pane", &pane_id.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(DETACHED_PROCESS);
    }
    cmd.spawn()?;
    Ok(())
}
