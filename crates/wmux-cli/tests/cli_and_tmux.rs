use wmux_cli::commands::{CliInvocation, parse_args};
use wmux_protocol::ipc::ClientRequest;
use wmux_protocol::layout::SplitAxis;
use wmux_protocol::model::{AgentStatus, PaneId};

#[test]
fn parses_semantic_status_and_notify_using_env_pane_fallback() {
    let env_pane = PaneId::new();
    let inv = parse_args(
        [
            "wmux",
            "--json",
            "status",
            "--state",
            "waiting",
            "--message",
            "Approve edit?",
        ],
        Some(env_pane),
    )
    .unwrap();

    assert!(inv.json);
    assert_eq!(
        inv.into_direct_request(),
        Some(ClientRequest::SetAgentStatus {
            pane_id: env_pane,
            status: AgentStatus::WaitingInput,
            message: Some("Approve edit?".to_string()),
        })
    );

    let notify = parse_args(
        [
            "wmux",
            "notify",
            "--title",
            "Claude Code",
            "--body",
            "Task completed",
            "--state",
            "completed",
        ],
        Some(env_pane),
    )
    .unwrap();
    assert_eq!(
        notify.into_direct_request(),
        Some(ClientRequest::Notify {
            pane_id: Some(env_pane),
            title: "Claude Code".to_string(),
            body: "Task completed".to_string(),
            status: Some(AgentStatus::Completed),
        })
    );
}

#[test]
fn translates_tmux_split_window_and_send_keys_accurately() {
    let target = PaneId::new();
    let split = parse_args(
        [
            "wmux",
            "tmux",
            "split-window",
            "-h",
            "-t",
            &target.to_string(),
        ],
        None,
    )
    .unwrap();
    assert_eq!(
        split.into_direct_request(),
        Some(ClientRequest::SplitPane {
            pane_id: target,
            axis: SplitAxis::Horizontal,
            cwd: None,
            shell_profile_id: None,
        })
    );

    let send = parse_args(
        [
            "wmux",
            "tmux",
            "send-keys",
            "-t",
            &target.to_string(),
            "cargo test",
            "Enter",
        ],
        None,
    )
    .unwrap();
    assert_eq!(
        send.into_direct_request(),
        Some(ClientRequest::SendInput {
            pane_id: target,
            data: b"cargo test\r".to_vec(),
        })
    );
}

#[test]
fn translates_tmux_new_session_and_capture_pane() {
    let target = PaneId::new();
    let new_sess = parse_args(
        [
            "wmux",
            "tmux",
            "new-session",
            "-s",
            "frontend",
            "-c",
            "E:\\web",
        ],
        None,
    )
    .unwrap();
    assert_eq!(
        new_sess.into_direct_request(),
        Some(ClientRequest::CreateWorkspace {
            name: Some("frontend".to_string()),
            cwd: Some("E:\\web".to_string()),
            shell_profile_id: None,
        })
    );

    let capture = parse_args(
        [
            "wmux",
            "tmux",
            "capture-pane",
            "-p",
            "-t",
            &target.to_string(),
            "-S",
            "-120",
        ],
        None,
    )
    .unwrap();
    assert_eq!(
        capture.into_direct_request(),
        Some(ClientRequest::CapturePane {
            pane_id: target,
            lines: Some(120),
        })
    );
}

#[test]
fn parses_semantic_workspace_and_pane_split_commands() {
    let target = PaneId::new();
    let inv: CliInvocation = parse_args(
        [
            "wmux",
            "pane",
            "split",
            "--pane",
            &target.to_string(),
            "--direction",
            "down",
        ],
        None,
    )
    .unwrap();
    assert_eq!(
        inv.into_direct_request(),
        Some(ClientRequest::SplitPane {
            pane_id: target,
            axis: SplitAxis::Vertical,
            cwd: None,
            shell_profile_id: None,
        })
    );
}

#[test]
fn parses_edit_command_with_vim_plus_line_and_colon_line_syntax() {
    let env_pane = PaneId::new();

    // `vi +42 E:\repo\src\main.rs` -> `wmux edit +42 E:\repo\src\main.rs`
    let inv1 = parse_args(["wmux", "edit", "+42", r"E:\repo\src\main.rs"], Some(env_pane)).unwrap();
    assert_eq!(
        inv1.into_direct_request(),
        Some(ClientRequest::OpenEditor {
            pane_id: Some(env_pane),
            path: r"E:\repo\src\main.rs".to_string(),
            line: Some(42),
        })
    );

    // `wmux edit E:\repo\src\lib.rs:18`
    let inv2 = parse_args(["wmux", "edit", r"E:\repo\src\lib.rs:18"], Some(env_pane)).unwrap();
    assert_eq!(
        inv2.into_direct_request(),
        Some(ClientRequest::OpenEditor {
            pane_id: Some(env_pane),
            path: r"E:\repo\src\lib.rs".to_string(),
            line: Some(18),
        })
    );
}

#[test]
fn parses_open_directory_and_context_menu_commands_and_handles_drive_roots() {
    use wmux_cli::commands::{CliAction, ContextMenuCmd, resolve_open_directory_arg};
    use wmux_cli::context_menu::{
        build_explorer_menu_entries, install_context_menu_under, is_context_menu_installed_under,
        uninstall_context_menu_under,
    };

    assert_eq!(resolve_open_directory_arg(r#"D:\."#), r"D:\");
    assert_eq!(resolve_open_directory_arg(r#"\\?\E:\AiTool\Demo\."#), r"E:\AiTool\Demo");

    let open_inv = parse_args(["wmux", "open", r"D:\."], None).unwrap();
    assert_eq!(
        open_inv.action,
        CliAction::OpenDirectory {
            cwd: r"D:\".to_string(),
            shell: None,
        }
    );

    let cm_inv = parse_args(["wmux", "context-menu", "install"], None).unwrap();
    assert_eq!(cm_inv.action, CliAction::ContextMenu(ContextMenuCmd::Install));

    let entries = build_explorer_menu_entries(
        r"Software\Classes",
        std::path::Path::new(r"C:\Tools\wmux\wmux.exe"),
    );
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries[0].command,
        r#""C:\Tools\wmux\wmux.exe" --open-dir "%V\.""#
    );

    #[cfg(windows)]
    {
        let test_prefix = format!(
            r"Software\wmux_test_ctx_{}",
            std::process::id()
        );
        assert!(!is_context_menu_installed_under(&test_prefix));
        install_context_menu_under(
            &test_prefix,
            std::path::Path::new(r"C:\Tools\wmux\wmux.exe"),
        )
        .unwrap();
        assert!(is_context_menu_installed_under(&test_prefix));
        uninstall_context_menu_under(&test_prefix).unwrap();
        assert!(!is_context_menu_installed_under(&test_prefix));
    }
}
