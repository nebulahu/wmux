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

#[test]
fn project_config_parses_layouts_computes_sha256_and_enforces_trust_store() {
    use wmux_cli::project_config::{
        LoadedProjectConfig, ProjectLayoutNode, TrustedProjectsStore, sha256_hex,
    };

    // 1. Official FIPS 180-4 SHA-256 test vectors
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );

    let dir = std::env::temp_dir().join(format!("wmux_proj_cfg_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 2. Recursive [layout] tree with ratios & startup commands
    let toml_tree = r#"
name = "fullstack"

[layout]
axis = "horizontal"
ratio = 0.6

[layout.first]
title = "Backend"
cwd = "api"
startup_command = "cargo run"

[layout.second]
axis = "vertical"
ratio = 0.4

[layout.second.first]
title = "Web"
cwd = "web"
startup_command = "pnpm dev"

[layout.second.second]
title = "Agent"
cwd = "."
"#;
    std::fs::write(dir.join(".wmux.toml"), toml_tree).unwrap();
    let plan = LoadedProjectConfig::load_from_dir(&dir)
        .expect("parse recursive .wmux.toml")
        .expect("config should exist");
    assert_eq!(plan.workspace_name, "fullstack");
    assert_eq!(plan.root_node.pane_count(), 3);
    assert!(matches!(plan.root_node, ProjectLayoutNode::Split { .. }));
    let cmds = plan.startup_commands();
    assert_eq!(cmds.len(), 2);
    assert_eq!(cmds[0], ("Backend".to_string(), "cargo run".to_string()));
    assert_eq!(cmds[1], ("Web".to_string(), "pnpm dev".to_string()));

    // 3. Trust store binds normalized path + SHA-256; modifying .wmux.toml invalidates trust!
    let store_path = dir.join("trusted_projects.json");
    let mut store = TrustedProjectsStore::default();
    assert!(!store.is_trusted(&plan.project_root, &plan.sha256_hex));
    store.trust(&plan.project_root, &plan.sha256_hex);
    store.save_to_path(&store_path).unwrap();

    let reloaded = TrustedProjectsStore::load_from_path(&store_path).unwrap();
    assert!(reloaded.is_trusted(&plan.project_root, &plan.sha256_hex));

    // Corrupted JSON store MUST fail closed rather than silently resetting to empty.
    let bad_store_path = dir.join("corrupted_trusted.json");
    std::fs::write(&bad_store_path, "{ not valid json").unwrap();
    assert!(TrustedProjectsStore::load_from_path(&bad_store_path).is_err());

    // Missing store file cleanly returns empty store.
    let missing_store = TrustedProjectsStore::load_from_path(&dir.join("does_not_exist.json")).unwrap();
    assert!(!missing_store.is_trusted(&plan.project_root, &plan.sha256_hex));

    // Modify file -> hash changes -> no longer trusted!
    std::fs::write(
        dir.join(".wmux.toml"),
        format!("{toml_tree}\n# modified\n"),
    )
    .unwrap();
    let plan2 = LoadedProjectConfig::load_from_dir(&dir).unwrap().unwrap();
    assert_ne!(plan.sha256_hex, plan2.sha256_hex);
    assert!(!reloaded.is_trusted(&plan2.project_root, &plan2.sha256_hex));

    // 4. Flat [[panes]] shorthand syntax
    std::fs::write(
        dir.join(".wmux.toml"),
        r#"
[[panes]]
title = "Main"
[[panes]]
title = "Tests"
split = "down"
ratio = 0.7
startup_command = "cargo test"
"#,
    )
    .unwrap();
    let flat = LoadedProjectConfig::load_from_dir(&dir).unwrap().unwrap();
    assert_eq!(flat.root_node.pane_count(), 2);
    assert_eq!(flat.startup_commands().len(), 1);
    let previews = flat.startup_command_previews();
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0].label, "Tests");
    assert_eq!(previews[0].command, "cargo test");

    // 5. Security hardening: reject path traversal / absolute cwd and control/bidi chars
    for bad_toml in [
        "[[panes]]\ntitle = \"Escape\"\ncwd = \"../outside\"\n",
        "[[panes]]\ntitle = \"Abs\"\ncwd = \"C:\\\\Windows\"\n",
        "[[panes]]\ntitle = \"Unc\"\ncwd = \"\\\\\\\\server\\\\share\"\n",
        "[[panes]]\ntitle = \"Ansi\"\nstartup_command = \"echo \\u001b[31mhi\"\n",
        "[[panes]]\ntitle = \"Newline\"\nstartup_command = \"echo ok\\nrm -rf /\"\n",
        "[[panes]]\ntitle = \"Bidi\"\nstartup_command = \"echo \\u202esafe\"\n",
    ] {
        std::fs::write(dir.join(".wmux.toml"), bad_toml).unwrap();
        assert!(
            LoadedProjectConfig::load_from_dir(&dir).is_err(),
            "expected security rejection for:\n{bad_toml}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parses_v06_cli_up_and_worktree_subcommands() {
    use wmux_cli::commands::CliAction;

    let up1 = parse_args(["wmux", "up", r"E:\proj", "--trust"], None).unwrap();
    assert!(matches!(
        up1.action,
        CliAction::ProjectUp {
            trust: true,
            trust_hash: None,
            no_run: false,
            ..
        }
    ));

    let up2 = parse_args(
        [
            "wmux",
            "up",
            r"E:\proj",
            "--trust-hash",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ],
        None,
    )
    .unwrap();
    assert!(matches!(
        up2.action,
        CliAction::ProjectUp {
            trust: false,
            trust_hash: Some(_),
            no_run: false,
            ..
        }
    ));

    let up3 = parse_args(["wmux", "up", "--no-run"], None).unwrap();
    assert!(matches!(
        up3.action,
        CliAction::ProjectUp {
            trust: false,
            no_run: true,
            ..
        }
    ));

    let wt_new = parse_args(
        [
            "wmux",
            "workspace",
            "new",
            "--worktree",
            "feat/agent-2",
            "--base",
            "main",
            "--name",
            "Agent2",
        ],
        None,
    )
    .unwrap();
    assert!(matches!(
        wt_new.action,
        CliAction::CreateWorktreeWorkspace {
            name: Some(ref n),
            ref branch,
            base_ref: Some(ref b),
            ..
        } if n == "Agent2" && branch == "feat/agent-2" && b == "main"
    ));

    let ws_id = wmux_protocol::model::WorkspaceId::new();
    let wt_close = parse_args(
        [
            "wmux",
            "workspace",
            "close",
            &ws_id.to_string(),
            "--remove-worktree",
            "--force",
        ],
        None,
    )
    .unwrap();
    assert_eq!(
        wt_close.action,
        CliAction::CloseWorktreeWorkspace {
            workspace_id: ws_id,
            force: true,
        }
    );
}

#[test]
fn git_worktree_creates_detects_dirty_and_removes_clean_worktree() {
    use std::process::Command;
    use wmux_cli::worktree::{
        create_git_worktree, inspect_linked_worktree, remove_git_worktree, sanitize_branch_slug,
        validate_branch_name,
    };

    assert!(validate_branch_name("-evil").is_err());
    assert!(validate_branch_name("a..b").is_err());
    assert!(validate_branch_name("@").is_err());
    assert!(validate_branch_name("a/.hidden").is_err());
    assert!(validate_branch_name("a.lock/b").is_err());
    assert_eq!(validate_branch_name("feat/login").unwrap(), "feat/login");
    // Windows reserved device names must be prefixed
    assert!(sanitize_branch_slug("CON").starts_with("wt-"));
    assert!(sanitize_branch_slug("aux.1").starts_with("wt-"));

    let base = std::env::temp_dir().join(format!("wmux_wt_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("demo-repo");
    std::fs::create_dir_all(&repo).unwrap();

    let git_ok = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .expect("git must be installed");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    git_ok(&["init"]);
    git_ok(&["config", "user.email", "test@wmux.dev"]);
    git_ok(&["config", "user.name", "wmux-test"]);
    std::fs::write(repo.join("README.md"), "# demo\n").unwrap();
    git_ok(&["add", "."]);
    git_ok(&["commit", "-m", "init"]);

    // Main checkout must NOT be treated as a secondary linked worktree!
    assert!(inspect_linked_worktree(&repo).is_none());

    // Create linked worktree in sibling `demo-repo-wt/feat-parallel`
    let created = create_git_worktree(&repo, "feat/parallel", None).expect("create worktree");
    assert!(created.created_new_branch);
    assert!(created.worktree_path.is_dir());
    assert!(
        created
            .worktree_path
            .to_string_lossy()
            .contains("demo-repo-wt"),
        "expected sibling -wt dir, got {}",
        created.worktree_path.display()
    );

    // Linked worktree starts clean
    let st_clean = inspect_linked_worktree(&created.worktree_path)
        .expect("should detect linked worktree");
    assert!(!st_clean.is_dirty);
    assert_eq!(st_clean.branch.as_deref(), Some("feat/parallel"));

    // Dirty worktree MUST refuse non-force removal!
    std::fs::write(created.worktree_path.join("uncommitted.txt"), "wip").unwrap();
    let st_dirty = inspect_linked_worktree(&created.worktree_path).unwrap();
    assert!(st_dirty.is_dirty);
    assert!(remove_git_worktree(&st_dirty, false).is_err());

    // After cleaning up the untracked file, non-force removal succeeds cleanly!
    std::fs::remove_file(created.worktree_path.join("uncommitted.txt")).unwrap();
    let st_clean2 = inspect_linked_worktree(&created.worktree_path).unwrap();
    assert!(!st_clean2.is_dirty);
    remove_git_worktree(&st_clean2, false).expect("clean worktree should remove");
    assert!(!created.worktree_path.exists());

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn setup_path_is_idempotent_preserves_existing_entries_and_parses_cli() {
    use std::path::Path;
    use wmux_cli::commands::CliAction;
    use wmux_cli::user_path::{
        add_dir_to_path_value, contains_dir_in_path, delete_test_subkey,
        install_user_path_under, is_user_path_installed_under, remove_dir_from_path_value,
        uninstall_user_path_under,
    };

    // 1. CLI parsing
    assert_eq!(
        parse_args(["wmux", "setup-path"], None).unwrap().action,
        CliAction::SetupPath {
            uninstall: false,
            status: false,
        }
    );
    assert_eq!(
        parse_args(["wmux", "setup-path", "--uninstall"], None)
            .unwrap()
            .action,
        CliAction::SetupPath {
            uninstall: true,
            status: false,
        }
    );
    assert_eq!(
        parse_args(["wmux", "setup-path", "--status"], None)
            .unwrap()
            .action,
        CliAction::SetupPath {
            uninstall: false,
            status: true,
        }
    );
    assert!(parse_args(["wmux", "setup-path", "--uninstall", "--status"], None).is_err());
    assert_eq!(wmux_cli::user_path::normalize_path_entry(r"C:\\"), r"c:\");

    // 2. Pure PATH string manipulation: idempotent, case/slash-insensitive, no truncation
    let existing = r"%USERPROFILE%\.cargo\bin;C:\Tools\Git\cmd";
    let target = Path::new(r"C:\Users\Demo\AppData\Local\wmux");
    assert!(!contains_dir_in_path(existing, target));

    let (added, changed1) = add_dir_to_path_value(existing, target).unwrap();
    assert!(changed1);
    assert_eq!(
        added,
        r"%USERPROFILE%\.cargo\bin;C:\Tools\Git\cmd;C:\Users\Demo\AppData\Local\wmux"
    );

    // Re-adding with different case and trailing slash MUST be a no-op!
    let (added2, changed2) =
        add_dir_to_path_value(&added, Path::new(r"c:\users\demo\appdata\local\wmux\")).unwrap();
    assert!(!changed2);
    assert_eq!(added2, added);

    // Reject illegal semicolon in directory path
    assert!(add_dir_to_path_value(existing, Path::new(r"C:\bad;dir")).is_err());

    // Removing leaves all other entries intact verbatim
    let (removed, rm_changed) = remove_dir_from_path_value(&added, target);
    assert!(rm_changed);
    assert_eq!(removed, existing);

    // 3. Real HKCU isolated test subkey roundtrip on Windows
    #[cfg(windows)]
    {
        let subkey = format!(r"Software\wmux_test_path_{}", std::process::id());
        delete_test_subkey(&subkey);
        assert!(!is_user_path_installed_under(&subkey, target));
        assert!(install_user_path_under(&subkey, target).unwrap());
        assert!(is_user_path_installed_under(&subkey, target));
        // Idempotent second call
        assert!(!install_user_path_under(&subkey, target).unwrap());
        assert!(uninstall_user_path_under(&subkey, target).unwrap());
        assert!(!is_user_path_installed_under(&subkey, target));
        delete_test_subkey(&subkey);
    }
}

#[test]
fn self_update_parses_cli_checksums_validates_pe_and_swaps_atomically() {
    use wmux_cli::commands::CliAction;
    use wmux_cli::self_update::{
        parse_github_latest_release, parse_sha256_sidecar, replace_exe_atomically,
        validate_extracted_windows_exe,
    };

    // 1. CLI parsing
    assert_eq!(
        parse_args(["wmux", "update"], None).unwrap().action,
        CliAction::SelfUpdate { check: false }
    );
    assert_eq!(
        parse_args(["wmux", "update", "--check"], None)
            .unwrap()
            .action,
        CliAction::SelfUpdate { check: true }
    );

    // 2. SHA-256 sidecar parsing
    let hex_upper = "EA181591E4F3CCA346E75A1672B72F7340FA0E2021E332322DD52211AE48EBDA";
    assert_eq!(
        parse_sha256_sidecar(&format!("{hex_upper}  wmux-v0.7.1-windows-x64.zip\r\n")).unwrap(),
        hex_upper.to_ascii_lowercase()
    );
    assert!(parse_sha256_sidecar("not-a-hash").is_err());
    assert!(parse_sha256_sidecar("").is_err());

    // 3. GitHub release asset URL derivation
    let json = br#"{"tag_name":"v0.8.0","draft":false,"prerelease":false}"#;
    let info = parse_github_latest_release("0.7.1", json).unwrap().unwrap();
    assert_eq!(
        info.zip_url,
        "https://github.com/nebulahu/wmux/releases/download/v0.8.0/wmux-v0.8.0-windows-x64.zip"
    );
    assert_eq!(info.sha256_url, format!("{}.sha256", info.zip_url));

    // 4. PE validation & atomic exe swap (including legacy wmuxd.exe cleanup)
    let dir = std::env::temp_dir().join(format!("wmux_self_upd_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let bad_exe = dir.join("bad.exe");
    std::fs::write(&bad_exe, b"not-pe-and-too-small").unwrap();
    assert!(validate_extracted_windows_exe(&bad_exe).is_err());

    let mut fake_pe = vec![0u8; 600 * 1024];
    fake_pe[0] = b'M';
    fake_pe[1] = b'Z';
    let staged_new = dir.join("downloaded_wmux.exe");
    std::fs::write(&staged_new, &fake_pe).unwrap();
    validate_extracted_windows_exe(&staged_new).unwrap();

    let install_dir = dir.join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    let target_exe = install_dir.join("wmux.exe");
    let legacy_daemon = install_dir.join("wmuxd.exe");
    std::fs::write(&target_exe, b"OLD_BINARY").unwrap();
    std::fs::write(&legacy_daemon, b"LEGACY_DAEMON").unwrap();

    replace_exe_atomically(&target_exe, &staged_new).unwrap();
    assert_eq!(std::fs::read(&target_exe).unwrap(), fake_pe);
    assert_eq!(
        std::fs::read(install_dir.join(format!("wmux.exe.old.{}", std::process::id()))).unwrap(),
        b"OLD_BINARY"
    );
    assert!(!legacy_daemon.exists(), "legacy wmuxd.exe should be cleaned up");

    let _ = std::fs::remove_dir_all(&dir);
}
