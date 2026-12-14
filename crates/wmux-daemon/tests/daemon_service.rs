use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tokio::sync::mpsc;
use wmux_daemon::notify::Notifier;
use wmux_daemon::pty::{PtyBackend, PtyEvent, PtyHandle, PtySpawnRequest};
use wmux_daemon::state::{DaemonBlockSettings, DaemonConfig, DaemonService};
use wmux_protocol::ipc::{
    ClientKind, ClientRequest, ServerEvent, ServerMessage, ServerResponse, encode_server_message,
};
use wmux_protocol::layout::{Direction, SplitAxis};
use wmux_protocol::model::{
    AgentStatus, BlockId, BlockState, NotificationRecord, PaneId, PaneLifecycle, ShellProfile,
};

struct FakePtyHandle {
    written: Arc<Mutex<Vec<u8>>>,
    resized: Arc<Mutex<Vec<(u16, u16)>>>,
    killed: Arc<Mutex<bool>>,
    fail_writes: Arc<Mutex<bool>>,
    shell_pid: Option<u32>,
}

impl PtyHandle for FakePtyHandle {
    fn write(&self, data: &[u8]) -> anyhow::Result<()> {
        if *self.fail_writes.lock().unwrap() {
            anyhow::bail!("simulated pty write failure");
        }
        self.written.lock().unwrap().extend_from_slice(data);
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) -> anyhow::Result<()> {
        self.resized.lock().unwrap().push((cols, rows));
        Ok(())
    }

    fn kill(&self) -> anyhow::Result<()> {
        *self.killed.lock().unwrap() = true;
        Ok(())
    }

    fn shell_pid(&self) -> Option<u32> {
        self.shell_pid
    }
}

type SharedBuf = Arc<Mutex<Vec<u8>>>;
type SharedFlag = Arc<Mutex<bool>>;

#[derive(Clone, Default)]
struct FakePtyBackend {
    senders: Arc<Mutex<HashMap<PaneId, mpsc::UnboundedSender<PtyEvent>>>>,
    spawned: Arc<Mutex<Vec<PtySpawnRequest>>>,
    written: Arc<Mutex<HashMap<PaneId, SharedBuf>>>,
    fail_writes: Arc<Mutex<HashMap<PaneId, SharedFlag>>>,
    shell_pid: Option<u32>,
}

impl FakePtyBackend {
    fn with_shell_pid(pid: u32) -> Self {
        Self {
            shell_pid: Some(pid),
            ..Self::default()
        }
    }

    fn emit_output(&self, pane_id: PaneId, bytes: &[u8]) {
        let tx = self.senders.lock().unwrap().get(&pane_id).cloned().unwrap();
        tx.send(PtyEvent::Output(bytes.to_vec())).unwrap();
    }

    fn written_bytes(&self, pane_id: PaneId) -> Vec<u8> {
        self.written
            .lock()
            .unwrap()
            .get(&pane_id)
            .map(|buf| buf.lock().unwrap().clone())
            .unwrap_or_default()
    }

    fn clear_written(&self, pane_id: PaneId) {
        if let Some(buf) = self.written.lock().unwrap().get(&pane_id) {
            buf.lock().unwrap().clear();
        }
    }

    fn set_fail_writes(&self, pane_id: PaneId, fail: bool) {
        if let Some(flag) = self.fail_writes.lock().unwrap().get(&pane_id) {
            *flag.lock().unwrap() = fail;
        }
    }

    fn spawn_count(&self) -> usize {
        self.spawned.lock().unwrap().len()
    }
}

impl PtyBackend for FakePtyBackend {
    fn spawn(
        &self,
        req: PtySpawnRequest,
    ) -> anyhow::Result<(Box<dyn PtyHandle>, mpsc::UnboundedReceiver<PtyEvent>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        let pane_id = req.pane_id;
        self.senders.lock().unwrap().insert(pane_id, tx);
        self.spawned.lock().unwrap().push(req);
        let written = Arc::new(Mutex::new(Vec::new()));
        let fail_writes = Arc::new(Mutex::new(false));
        self.written
            .lock()
            .unwrap()
            .insert(pane_id, Arc::clone(&written));
        self.fail_writes
            .lock()
            .unwrap()
            .insert(pane_id, Arc::clone(&fail_writes));
        let handle = FakePtyHandle {
            written,
            resized: Arc::new(Mutex::new(Vec::new())),
            killed: Arc::new(Mutex::new(false)),
            fail_writes,
            shell_pid: self.shell_pid,
        };
        Ok((Box::new(handle), rx))
    }
}

#[derive(Clone, Default)]
struct RecordingNotifier {
    sent: Arc<Mutex<Vec<NotificationRecord>>>,
}

impl RecordingNotifier {
    fn sent(&self) -> Vec<NotificationRecord> {
        self.sent.lock().unwrap().clone()
    }
}

impl Notifier for RecordingNotifier {
    fn notify(&self, record: &NotificationRecord) {
        self.sent.lock().unwrap().push(record.clone());
    }
}

fn make_service(
    dir: &TempDir,
    pty: FakePtyBackend,
    notifier: RecordingNotifier,
) -> DaemonService {
    let config = DaemonConfig {
        pipe_name: r"\\.\pipe\wmux-test".to_string(),
        snapshot_path: dir.path().join("snapshot.json"),
        shells: vec![ShellProfile::default_windows()],
    };
    DaemonService::new(config, Arc::new(pty), Arc::new(notifier))
}

#[tokio::test]
async fn preserves_terminal_output_while_gui_is_disconnected() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let notifier = RecordingNotifier::default();
    let daemon = make_service(&dir, pty.clone(), notifier);

    let (gui1, _rx1) = daemon.register_client(ClientKind::Gui, true).await;
    let resp = daemon
        .handle_request(
            gui1,
            ClientRequest::CreateWorkspace {
                name: Some("api".to_string()),
                cwd: Some("E:\\repo".to_string()),
                shell_profile_id: None,
            },
        )
        .await;
    let pane_id = match resp {
        ServerResponse::WorkspaceCreated { pane, .. } => pane.id,
        other => panic!("unexpected response: {other:?}"),
    };

    pty.emit_output(pane_id, b"before-close\r\n");
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    // Close GUI client completely; daemon must keep running and absorbing output.
    daemon.unregister_client(gui1).await;
    pty.emit_output(pane_id, b"during-close-agent-work\r\n");
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    // Reopen fresh GUI client and verify both outputs are intact.
    let (gui2, _rx2) = daemon.register_client(ClientKind::Gui, true).await;
    let captured = daemon
        .handle_request(
            gui2,
            ClientRequest::CapturePane {
                pane_id,
                lines: Some(20),
            },
        )
        .await;
    match captured {
        ServerResponse::CapturedText { text, .. } => {
            assert!(text.contains("before-close"), "text: {text:?}");
            assert!(text.contains("during-close-agent-work"), "text: {text:?}");
        }
        other => panic!("unexpected capture response: {other:?}"),
    }
}

#[tokio::test]
async fn cross_reboot_snapshot_restores_skeleton_and_wakes_lazily() {
    let dir = TempDir::new().unwrap();
    let pty1 = FakePtyBackend::default();
    let notifier1 = RecordingNotifier::default();
    let daemon1 = make_service(&dir, pty1.clone(), notifier1);

    let (c1, _) = daemon1.register_client(ClientKind::Cli, false).await;
    let ws1 = match daemon1
        .handle_request(
            c1,
            ClientRequest::CreateWorkspace {
                name: Some("alpha".to_string()),
                cwd: Some("E:\\alpha".to_string()),
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { workspace, .. } => workspace.id,
        other => panic!("unexpected: {other:?}"),
    };
    let ws2 = match daemon1
        .handle_request(
            c1,
            ClientRequest::CreateWorkspace {
                name: Some("beta".to_string()),
                cwd: Some("E:\\beta".to_string()),
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { workspace, .. } => workspace.id,
        other => panic!("unexpected: {other:?}"),
    };
    daemon1
        .handle_request(c1, ClientRequest::FocusWorkspace { workspace_id: ws1 })
        .await;
    daemon1.save_snapshot().await.unwrap();
    drop(daemon1);

    // Simulate reboot: construct fresh DaemonService pointing at the same snapshot file.
    let pty2 = FakePtyBackend::default();
    let notifier2 = RecordingNotifier::default();
    let daemon2 = make_service(&dir, pty2.clone(), notifier2);
    daemon2.restore_snapshot_if_present().await.unwrap();

    // Active workspace (ws1) wakes lazily on first focus or restore, while ws2 stays Dormant!
    let (c2, _) = daemon2.register_client(ClientKind::Gui, true).await;
    let state = match daemon2.handle_request(c2, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(state.workspaces.len(), 2);
    assert_eq!(pty2.spawn_count(), 0, "no panes spawned until workspace is activated");
    assert!(state.panes.iter().all(|p| p.lifecycle == PaneLifecycle::Dormant));

    // Focus ws1 -> spawns only ws1's pane, ws2 remains Dormant.
    daemon2
        .handle_request(c2, ClientRequest::FocusWorkspace { workspace_id: ws1 })
        .await;
    assert_eq!(pty2.spawn_count(), 1);
    let state_after_ws1 = match daemon2.handle_request(c2, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    let ws2_pane = state_after_ws1
        .panes
        .iter()
        .find(|p| p.workspace_id == ws2)
        .unwrap();
    assert_eq!(ws2_pane.lifecycle, PaneLifecycle::Dormant);

    // Focus ws2 -> wakes ws2's pane lazily.
    daemon2
        .handle_request(c2, ClientRequest::FocusWorkspace { workspace_id: ws2 })
        .await;
    assert_eq!(pty2.spawn_count(), 2);
}

#[tokio::test]
async fn fires_os_notification_when_gui_closed_and_clears_unread_on_focus() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let notifier = RecordingNotifier::default();
    let daemon = make_service(&dir, pty.clone(), notifier.clone());

    let (gui, _) = daemon.register_client(ClientKind::Gui, true).await;
    daemon
        .handle_request(gui, ClientRequest::SetWindowFocus { focused: true })
        .await;
    let (ws_id, pane_id) = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("agent".to_string()),
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { workspace, pane } => (workspace.id, pane.id),
        other => panic!("unexpected: {other:?}"),
    };

    // Focused GUI watching this exact pane -> no OS toast spam.
    let (cli, _) = daemon.register_client(ClientKind::Cli, false).await;
    daemon
        .handle_request(
            cli,
            ClientRequest::Notify {
                pane_id: Some(pane_id),
                title: "Claude".to_string(),
                body: "Done".to_string(),
                status: Some(AgentStatus::Completed),
            },
        )
        .await;
    assert_eq!(notifier.sent().len(), 0);

    // Close GUI -> OSC 9 notification must increment unread and fire OS toast!
    daemon.unregister_client(gui).await;
    pty.emit_output(pane_id, b"\x1b]9;Waiting for tool approval\x07");
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    assert_eq!(notifier.sent().len(), 1);
    assert_eq!(notifier.sent()[0].pane_id, pane_id);
    assert_eq!(notifier.sent()[0].body, "Waiting for tool approval");

    let state = match daemon.handle_request(cli, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    let ws = state.workspaces.iter().find(|w| w.id == ws_id).unwrap();
    assert_eq!(ws.unread_count, 1);

    // Reopen GUI and focus pane -> clears unread count.
    let (gui2, _) = daemon.register_client(ClientKind::Gui, true).await;
    daemon
        .handle_request(gui2, ClientRequest::FocusPane { pane_id })
        .await;
    let state2 = match daemon.handle_request(gui2, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    let ws2 = state2.workspaces.iter().find(|w| w.id == ws_id).unwrap();
    assert_eq!(ws2.unread_count, 0);
}

#[tokio::test]
async fn splits_navigates_and_toggles_zoom_via_daemon_requests() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let notifier = RecordingNotifier::default();
    let daemon = make_service(&dir, pty, notifier);

    let (gui, _) = daemon.register_client(ClientKind::Gui, true).await;
    let (tab_id, p1) = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("dev".to_string()),
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { pane, .. } => (pane.tab_id, pane.id),
        other => panic!("unexpected: {other:?}"),
    };

    let p2 = match daemon
        .handle_request(
            gui,
            ClientRequest::SplitPane {
                pane_id: p1,
                axis: SplitAxis::Horizontal,
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::PaneCreated { pane } => pane.id,
        other => panic!("unexpected: {other:?}"),
    };

    daemon
        .handle_request(
            gui,
            ClientRequest::FocusDirection {
                tab_id,
                direction: Direction::Left,
            },
        )
        .await;
    daemon
        .handle_request(
            gui,
            ClientRequest::ToggleZoom {
                tab_id,
                pane_id: p1,
            },
        )
        .await;

    let state = match daemon.handle_request(gui, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    let tab = &state.workspaces[0].tabs[0];
    assert_eq!(tab.active_pane, p1);
    assert_eq!(tab.layout.zoomed_pane, Some(p1));
    assert_eq!(tab.layout.pane_ids().len(), 2);
    assert!(tab.layout.contains(p2));
}

#[tokio::test]
async fn create_workspace_defaults_cwd_to_user_home_directory() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let notifier = RecordingNotifier::default();
    let daemon = make_service(&dir, pty, notifier);

    let (gui, _) = daemon.register_client(ClientKind::Gui, true).await;
    let resp = daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: None,
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await;
    let expected_home = dirs::home_dir().map(|p| p.to_string_lossy().into_owned());
    match resp {
        ServerResponse::WorkspaceCreated { workspace, pane } => {
            assert_eq!(workspace.cwd, expected_home);
            assert_eq!(pane.cwd, expected_home);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[tokio::test]
async fn new_workspace_inherits_existing_cwd_or_uses_explicit_path_and_renames_persist() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let notifier = RecordingNotifier::default();
    let daemon = make_service(&dir, pty.clone(), notifier);

    let (gui, _) = daemon.register_client(ClientKind::Gui, true).await;

    // 1. First workspace with explicit path.
    let (ws1_id, tab1_id) = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: None,
                cwd: Some("E:\\projects\\backend".to_string()),
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { workspace, .. } => {
            assert_eq!(workspace.name, "backend");
            assert_eq!(workspace.cwd.as_deref(), Some("E:\\projects\\backend"));
            (workspace.id, workspace.active_tab)
        }
        other => panic!("unexpected: {other:?}"),
    };

    // 2. Second workspace with cwd=None inherits existing workspace's directory.
    match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: None,
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { workspace, pane } => {
            assert_eq!(workspace.cwd.as_deref(), Some("E:\\projects\\backend"));
            assert_eq!(pane.cwd.as_deref(), Some("E:\\projects\\backend"));
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 3. Blank rename is rejected; trimmed valid rename updates workspace & tab and persists.
    let blank_ws = daemon
        .handle_request(
            gui,
            ClientRequest::RenameWorkspace {
                workspace_id: ws1_id,
                name: "   ".to_string(),
            },
        )
        .await;
    assert!(matches!(blank_ws, ServerResponse::Error { .. }));

    let blank_tab = daemon
        .handle_request(
            gui,
            ClientRequest::RenameTab {
                tab_id: tab1_id,
                title: "  ".to_string(),
            },
        )
        .await;
    assert!(matches!(blank_tab, ServerResponse::Error { .. }));

    assert_eq!(
        daemon
            .handle_request(
                gui,
                ClientRequest::RenameWorkspace {
                    workspace_id: ws1_id,
                    name: "  API 服务  ".to_string(),
                },
            )
            .await,
        ServerResponse::Ack
    );
    assert_eq!(
        daemon
            .handle_request(
                gui,
                ClientRequest::RenameTab {
                    tab_id: tab1_id,
                    title: "  开发终端  ".to_string(),
                },
            )
            .await,
        ServerResponse::Ack
    );

    // Verify snapshot reload preserves renamed workspace and tab.
    let daemon2 = make_service(&dir, FakePtyBackend::default(), RecordingNotifier::default());
    daemon2.restore_snapshot_if_present().await.unwrap();
    let (gui2, _) = daemon2.register_client(ClientKind::Gui, false).await;
    let state = match daemon2.handle_request(gui2, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    let ws1 = state.workspaces.iter().find(|w| w.id == ws1_id).unwrap();
    assert_eq!(ws1.name, "API 服务");
    assert_eq!(ws1.tabs[0].title, "开发终端");
}

#[tokio::test]
async fn open_editor_request_broadcasts_event_to_gui_and_shims_create_vi_and_vim() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let notifier = RecordingNotifier::default();
    let daemon = make_service(&dir, pty, notifier);

    let (gui, mut gui_rx) = daemon.register_client(ClientKind::Gui, true).await;
    let mut rx = gui_rx.take().unwrap();
    let (cli, _) = daemon.register_client(ClientKind::Cli, false).await;

    let resp = daemon
        .handle_request(
            cli,
            ClientRequest::OpenEditor {
                pane_id: None,
                path: r"E:\repo\src\main.rs".to_string(),
                line: Some(25),
            },
        )
        .await;
    assert_eq!(resp, ServerResponse::Ack);

    let ev = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ev,
        wmux_protocol::ipc::ServerEvent::OpenEditor {
            pane_id: None,
            path: r"E:\repo\src\main.rs".to_string(),
            line: Some(25),
        }
    );

    let shim_dir = dir.path().join("shims");
    wmux_daemon::pty::ensure_editor_shims_at(&shim_dir, std::path::Path::new(r"C:\wmux\wmux.exe"))
        .unwrap();
    let vi_cmd = std::fs::read_to_string(shim_dir.join("vi.cmd")).unwrap();
    let vim_cmd = std::fs::read_to_string(shim_dir.join("vim.cmd")).unwrap();
    assert!(vi_cmd.contains(r"C:\wmux\wmux.exe"));
    assert!(vi_cmd.contains("edit"));
    assert!(vim_cmd.contains("edit"));
    assert!(shim_dir.join("vi").exists());
    assert!(shim_dir.join("vim").exists());
    let _ = gui;
}

#[tokio::test]
async fn independent_top_level_tabs_create_new_workspace_isolate_sidebars_switch_and_persist() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let notifier = RecordingNotifier::default();
    let daemon = make_service(&dir, pty.clone(), notifier);

    let (gui, _) = daemon.register_client(ClientKind::Gui, true).await;

    // 1. First workspace automatically initializes the "main" top-level tab.
    let ws1 = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("api".to_string()),
                cwd: Some("E:\\proj\\api".to_string()),
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { workspace, .. } => workspace.id,
        other => panic!("unexpected: {other:?}"),
    };

    // 2. Adding a workspace while on "main" attaches it to "main".
    let ws2 = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("worker".to_string()),
                cwd: Some("E:\\proj\\worker".to_string()),
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { workspace, .. } => workspace.id,
        other => panic!("unexpected: {other:?}"),
    };

    let state1 = match daemon.handle_request(gui, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(state1.top_tabs.len(), 1);
    let main_tab_id = state1.top_tabs[0].id;
    assert_eq!(state1.top_tabs[0].title, "main");
    assert_eq!(state1.active_top_tab, Some(main_tab_id));
    assert_eq!(state1.top_tabs[0].workspace_ids, vec![ws1, ws2]);
    assert_eq!(state1.top_tabs[0].active_workspace, Some(ws2));

    // 3. Adding a new top-level tab creates a brand-new workspace and switches to both.
    let (tab2_id, ws3) = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateTab {
                workspace_id: Some(ws2),
                title: None,
                cwd: Some("E:\\proj\\web".to_string()),
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::TabCreated { tab, pane } => {
            assert_eq!(tab.title, "tab-2");
            assert_eq!(tab.workspace_id, pane.workspace_id);
            (tab.id, tab.workspace_id)
        }
        other => panic!("unexpected: {other:?}"),
    };
    assert_ne!(ws3, ws1);
    assert_ne!(ws3, ws2);

    let state2 = match daemon.handle_request(gui, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(state2.top_tabs.len(), 2);
    assert_eq!(state2.active_top_tab, Some(tab2_id));
    assert_eq!(state2.active_workspace, Some(ws3));
    assert_eq!(state2.top_tabs[0].workspace_ids, vec![ws1, ws2]);
    assert_eq!(state2.top_tabs[1].workspace_ids, vec![ws3]);
    assert_eq!(state2.top_tabs[1].active_workspace, Some(ws3));

    // 4. Adding a workspace while on tab-2 isolates it inside tab-2, not main.
    let ws4 = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("docs".to_string()),
                cwd: Some("E:\\proj\\docs".to_string()),
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { workspace, .. } => workspace.id,
        other => panic!("unexpected: {other:?}"),
    };
    let state3 = match daemon.handle_request(gui, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(state3.top_tabs[0].workspace_ids, vec![ws1, ws2]);
    assert_eq!(state3.top_tabs[1].workspace_ids, vec![ws3, ws4]);
    assert_eq!(state3.top_tabs[1].active_workspace, Some(ws4));

    // 5. Switching back to main restores main's active workspace (ws2); switching to tab-2 restores ws4.
    let state_main = match daemon
        .handle_request(
            gui,
            ClientRequest::FocusTab {
                workspace_id: None,
                tab_id: main_tab_id,
            },
        )
        .await
    {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(state_main.active_top_tab, Some(main_tab_id));
    assert_eq!(state_main.active_workspace, Some(ws2));

    let state_tab2 = match daemon
        .handle_request(
            gui,
            ClientRequest::FocusTab {
                workspace_id: None,
                tab_id: tab2_id,
            },
        )
        .await
    {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(state_tab2.active_top_tab, Some(tab2_id));
    assert_eq!(state_tab2.active_workspace, Some(ws4));

    // 6. Rename top-level tab and verify snapshot round-trip preserves both tabs and isolation.
    assert_eq!(
        daemon
            .handle_request(
                gui,
                ClientRequest::RenameTab {
                    tab_id: tab2_id,
                    title: "Frontend".to_string(),
                },
            )
            .await,
        ServerResponse::Ack
    );

    let daemon2 = make_service(&dir, FakePtyBackend::default(), RecordingNotifier::default());
    daemon2.restore_snapshot_if_present().await.unwrap();
    let (gui2, _) = daemon2.register_client(ClientKind::Gui, false).await;
    let restored = match daemon2.handle_request(gui2, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(restored.top_tabs.len(), 2);
    assert_eq!(restored.top_tabs[0].title, "main");
    assert_eq!(restored.top_tabs[0].workspace_ids, vec![ws1, ws2]);
    assert_eq!(restored.top_tabs[1].title, "Frontend");
    assert_eq!(restored.top_tabs[1].workspace_ids, vec![ws3, ws4]);
    assert_eq!(restored.active_top_tab, Some(tab2_id));
    assert_eq!(restored.active_workspace, Some(ws4));

    // 7. Closing tab-2 removes all its workspaces and falls back cleanly to main (ws2).
    assert_eq!(
        daemon
            .handle_request(gui, ClientRequest::CloseTab { tab_id: tab2_id })
            .await,
        ServerResponse::Ack
    );
    let after_close = match daemon.handle_request(gui, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(after_close.top_tabs.len(), 1);
    assert_eq!(after_close.active_top_tab, Some(main_tab_id));
    assert_eq!(after_close.active_workspace, Some(ws2));
    assert_eq!(after_close.workspaces.len(), 2);
}

#[tokio::test]
async fn migrates_legacy_v1_snapshot_without_top_tabs_into_main_tab() {
    let dir = TempDir::new().unwrap();
    let ws_id = wmux_protocol::model::WorkspaceId::new();
    let tab_id = wmux_protocol::model::TabId::new();
    let pane_id = PaneId::new();
    let legacy_json = serde_json::json!({
        "schema_version": 1,
        "active_workspace": ws_id,
        "workspaces": [{
            "id": ws_id,
            "name": "legacy",
            "active_tab": tab_id,
            "tabs": [{
                "id": tab_id,
                "title": "main",
                "active_pane": pane_id,
                "layout": {
                    "root": { "kind": "leaf", "pane_id": pane_id },
                    "zoomed_pane": null
                },
                "panes": [{
                    "id": pane_id,
                    "title": "PowerShell",
                    "cwd": "E:\\legacy",
                    "shell": ShellProfile::default_windows()
                }]
            }]
        }]
    });
    std::fs::write(
        dir.path().join("snapshot.json"),
        serde_json::to_string_pretty(&legacy_json).unwrap(),
    )
    .unwrap();

    let daemon = make_service(&dir, FakePtyBackend::default(), RecordingNotifier::default());
    assert!(daemon.restore_snapshot_if_present().await.unwrap());
    let (gui, _) = daemon.register_client(ClientKind::Gui, false).await;
    let state = match daemon.handle_request(gui, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(state.top_tabs.len(), 1);
    assert_eq!(state.top_tabs[0].title, "main");
    assert_eq!(state.top_tabs[0].workspace_ids, vec![ws_id]);
    assert_eq!(state.active_top_tab, Some(state.top_tabs[0].id));
    assert_eq!(state.active_workspace, Some(ws_id));
}

#[tokio::test]
async fn open_directory_merges_into_single_gui_window_and_isolates_tab_and_workspace() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let daemon = make_service(&dir, pty.clone(), RecordingNotifier::default());

    // 1. Before any GUI connects, OpenDirectory reports `gui_already_open = false`.
    let (cli, _) = daemon.register_client(ClientKind::Cli, false).await;
    let (tab1_id, ws1_id, pane1_id) = match daemon
        .handle_request(
            cli,
            ClientRequest::OpenDirectory {
                cwd: r"D:\webcode\asus-plus\.".to_string(),
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::DirectoryOpened {
            tab,
            workspace,
            pane,
            gui_already_open,
        } => {
            assert!(!gui_already_open);
            assert_eq!(tab.title, "asus-plus");
            assert_eq!(workspace.name, "asus-plus");
            assert_eq!(pane.cwd.as_deref(), Some(r"D:\webcode\asus-plus"));
            (tab.id, workspace.id, pane.id)
        }
        other => panic!("unexpected response: {other:?}"),
    };

    // 2. Now a GUI client connects and resizes its viewport to 140x42.
    let (gui, mut gui_events) = daemon.register_client(ClientKind::Gui, true).await;
    assert_eq!(
        daemon
            .handle_request(
                gui,
                ClientRequest::ResizePane {
                    pane_id: pane1_id,
                    cols: 140,
                    rows: 42,
                },
            )
            .await,
        ServerResponse::Ack
    );
    while gui_events.as_mut().unwrap().try_recv().is_ok() {}

    // 3. Second OpenDirectory from Explorer right-click detects `gui_already_open = true`,
    //    spawns at 140x42 immediately, creates an isolated second TopTab + Workspace, and emits ActivatePane!
    let (tab2_id, ws2_id, pane2_id) = match daemon
        .handle_request(
            cli,
            ClientRequest::OpenDirectory {
                cwd: r"D:\.".to_string(),
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::DirectoryOpened {
            tab,
            workspace,
            pane,
            gui_already_open,
        } => {
            assert!(gui_already_open);
            assert_eq!(tab.title, "D:");
            assert_eq!(workspace.name, "D:");
            assert_eq!(pane.cols, 140);
            assert_eq!(pane.rows, 42);
            (tab.id, workspace.id, pane.id)
        }
        other => panic!("unexpected response: {other:?}"),
    };
    assert_ne!(tab1_id, tab2_id);
    assert_ne!(ws1_id, ws2_id);

    let mut saw_activate = false;
    while let Ok(ev) = gui_events.as_mut().unwrap().try_recv() {
        if let wmux_protocol::ipc::ServerEvent::ActivatePane { pane_id, .. } = ev
            && pane_id == pane2_id
        {
            saw_activate = true;
        }
    }
    assert!(saw_activate, "GUI should receive ActivatePane to restore & focus window");

    // 4. Creating another workspace in the same folder within tab2 disambiguates name (`D:-2`).
    let ws2_second = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: None,
                cwd: Some(r"D:\".to_string()),
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { workspace, .. } => workspace,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(ws2_second.name, "D:-2");

    let state = match daemon.handle_request(gui, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(state.top_tabs.len(), 2);
    assert_eq!(state.top_tabs[0].workspace_ids, vec![ws1_id]);
    assert_eq!(state.top_tabs[1].workspace_ids, vec![ws2_id, ws2_second.id]);
}

#[tokio::test]
async fn broadcasts_pane_command_finished_event_on_osc133() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let notifier = RecordingNotifier::default();
    let daemon = make_service(&dir, pty.clone(), notifier);

    let (gui, mut gui_events) = daemon.register_client(ClientKind::Gui, true).await;
    let pane_id = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("agent-test".to_string()),
                cwd: Some("E:\\repo".to_string()),
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { pane, .. } => pane.id,
        other => panic!("unexpected response: {other:?}"),
    };

    pty.emit_output(pane_id, b"running checks...\r\n\x1b]133;D;42\x07PS E:\\repo> ");

    let rx = gui_events.as_mut().unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut observed_code = None;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ev)) =
            tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv()).await
            && let wmux_protocol::ipc::ServerEvent::PaneCommandFinished {
                pane_id: pid,
                exit_code,
            } = ev
            && pid == pane_id
        {
            observed_code = Some(exit_code);
            break;
        }
    }

    assert_eq!(observed_code, Some(Some(42)));
}

#[tokio::test]
async fn coalesces_burst_pty_output_into_screen_deltas_and_throttles_hidden_workspaces() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let notifier = RecordingNotifier::default();
    let svc = make_service(&dir, pty.clone(), notifier);

    let (gui, mut gui_events) = svc.register_client(ClientKind::Gui, true).await;
    let (ws1_id, p1_id) = match svc
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("ws-1".to_string()),
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { workspace, pane } => (workspace.id, pane.id),
        other => panic!("unexpected: {other:?}"),
    };

    // Sync initial baseline via GetScreen.
    let mut screen1 = match svc
        .handle_request(gui, ClientRequest::GetScreen { pane_id: p1_id })
        .await
    {
        ServerResponse::Screen(s) => s,
        other => panic!("unexpected: {other:?}"),
    };

    // Burst 40 tiny PTY chunks back-to-back: 10ms coalescer must merge them into very few deltas!
    for i in 0..40 {
        pty.emit_output(p1_id, format!("burst-{i}\r\n").as_bytes());
    }
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;

    let rx = gui_events.as_mut().unwrap();
    let mut delta_count = 0usize;
    while let Ok(ev) = rx.try_recv() {
        if let wmux_protocol::ipc::ServerEvent::ScreenDelta(delta) = ev
            && delta.pane_id == p1_id
        {
            assert!(screen1.apply_delta(&delta));
            delta_count += 1;
        }
    }
    assert!(
        (1..=5).contains(&delta_count),
        "expected 40 burst chunks to coalesce into 1..=5 deltas, got {delta_count}"
    );
    let last_visible: String = screen1
        .rows_data
        .iter()
        .map(|r| r.iter().map(|c| c.ch).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        last_visible.contains("burst-39"),
        "expected final burst line in applied screen, got:\n{last_visible}"
    );

    // Create ws-2 (which becomes active). Output on hidden ws-1 must NOT emit ScreenDelta until refocused!
    let (_ws2_id, _p2_id) = match svc
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("ws-2".to_string()),
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { workspace, pane } => (workspace.id, pane.id),
        other => panic!("unexpected: {other:?}"),
    };
    while rx.try_recv().is_ok() {}

    pty.emit_output(p1_id, b"background-job-done\r\n");
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    while let Ok(ev) = rx.try_recv() {
        if let wmux_protocol::ipc::ServerEvent::ScreenDelta(d) = ev {
            assert_ne!(
                d.pane_id, p1_id,
                "hidden workspace pane must not stream realtime ScreenDelta"
            );
        }
    }

    // Focusing ws-1 immediately flushes the accumulated delta for p1_id!
    let _ = svc
        .handle_request(gui, ClientRequest::FocusWorkspace { workspace_id: ws1_id })
        .await;
    let mut caught_up = false;
    while let Ok(ev) = rx.try_recv() {
        if let wmux_protocol::ipc::ServerEvent::ScreenDelta(d) = ev
            && d.pane_id == p1_id
        {
            assert!(screen1.apply_delta(&d));
            caught_up = true;
        }
    }
    assert!(caught_up, "expected catch-up ScreenDelta upon focusing ws-1");
}

#[tokio::test]
async fn reorders_top_tabs_and_workspaces_and_persists_across_snapshot_restore() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let notifier = RecordingNotifier::default();
    let svc = make_service(&dir, pty.clone(), notifier);

    let (gui, _) = svc.register_client(ClientKind::Gui, false).await;

    // Create 3 top-level tabs: t1, t2, t3.
    let t1 = match svc
        .handle_request(
            gui,
            ClientRequest::CreateTab {
                workspace_id: None,
                title: Some("alpha".to_string()),
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::TabCreated { tab, .. } => tab.id,
        other => panic!("unexpected: {other:?}"),
    };
    // Add two extra workspaces inside t1 so t1 has [ws_a, ws_b, ws_c].
    let _ = svc
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("ws-b".to_string()),
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await;
    let ws_c = match svc
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("ws-c".to_string()),
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { workspace, .. } => workspace.id,
        other => panic!("unexpected: {other:?}"),
    };

    let t2 = match svc
        .handle_request(
            gui,
            ClientRequest::CreateTab {
                workspace_id: None,
                title: Some("beta".to_string()),
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::TabCreated { tab, .. } => tab.id,
        other => panic!("unexpected: {other:?}"),
    };
    let t3 = match svc
        .handle_request(
            gui,
            ClientRequest::CreateTab {
                workspace_id: None,
                title: Some("gamma".to_string()),
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::TabCreated { tab, .. } => tab.id,
        other => panic!("unexpected: {other:?}"),
    };

    // Move t3 to index 0 -> [t3, t1, t2].
    let state_after_tab = match svc
        .handle_request(
            gui,
            ClientRequest::ReorderTopTab {
                tab_id: t3,
                target_index: 0,
            },
        )
        .await
    {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    let top_ids: Vec<_> = state_after_tab.top_tabs.iter().map(|t| t.id).collect();
    assert_eq!(top_ids, vec![t3, t1, t2]);

    // Move ws_c inside t1 to index 0 -> [ws_c, ws_a, ws_b].
    let state_after_ws = match svc
        .handle_request(
            gui,
            ClientRequest::ReorderWorkspace {
                top_tab_id: Some(t1),
                workspace_id: ws_c,
                target_index: 0,
            },
        )
        .await
    {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    let t1_info = state_after_ws.top_tabs.iter().find(|t| t.id == t1).unwrap();
    assert_eq!(t1_info.workspace_ids[0], ws_c);

    // Verify new order survives full daemon snapshot restore!
    let svc2 = make_service(&dir, FakePtyBackend::default(), RecordingNotifier::default());
    svc2.restore_snapshot_if_present().await.unwrap();
    let (gui2, _) = svc2.register_client(ClientKind::Gui, false).await;
    let restored = match svc2.handle_request(gui2, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    let restored_top_ids: Vec<_> = restored.top_tabs.iter().map(|t| t.id).collect();
    assert_eq!(restored_top_ids, vec![t3, t1, t2]);
    let restored_t1 = restored.top_tabs.iter().find(|t| t.id == t1).unwrap();
    assert_eq!(restored_t1.workspace_ids[0], ws_c);
}

#[tokio::test]
async fn restore_snapshot_refreshes_legacy_builtin_shell_profile_hooks() {
    use wmux_protocol::layout::SplitTree;
    use wmux_protocol::model::{TabId, WorkspaceId};
    use wmux_protocol::snapshot::{
        PaneSnapshot, SNAPSHOT_SCHEMA_VERSION, TabSnapshot, TopTabSnapshot,
        WorkspaceRecordSnapshot, WorkspaceSnapshot,
    };

    let dir = TempDir::new().unwrap();
    let snapshot_path = dir.path().join("snapshot.json");
    let top_tab_id = TabId::new();
    let ws_id = WorkspaceId::new();
    let inner_tab_id = TabId::new();
    let pane_id = PaneId::new();

    // Simulate a legacy v0.7.3 snapshot whose serialized `powershell` profile lacks OSC 133;A/B/C.
    let legacy_shell = ShellProfile {
        id: "powershell".to_string(),
        name: "Windows PowerShell".to_string(),
        program: "powershell.exe".to_string(),
        args: vec!["-NoLogo".to_string(), "-NoExit".to_string(), "-Command".to_string(), "legacy_only_133D".to_string()],
        env: Vec::new(),
    };
    let snap = WorkspaceSnapshot {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        active_top_tab: Some(top_tab_id),
        top_tabs: vec![TopTabSnapshot {
            id: top_tab_id,
            title: "main".to_string(),
            active_workspace: Some(ws_id),
            workspace_ids: vec![ws_id],
        }],
        active_workspace: Some(ws_id),
        workspaces: vec![WorkspaceRecordSnapshot {
            id: ws_id,
            name: "legacy".to_string(),
            active_tab: inner_tab_id,
            tabs: vec![TabSnapshot {
                id: inner_tab_id,
                title: "main".to_string(),
                active_pane: pane_id,
                layout: SplitTree::single(pane_id),
                panes: vec![PaneSnapshot {
                    id: pane_id,
                    title: "Windows PowerShell".to_string(),
                    cwd: Some("D:\\".to_string()),
                    shell: legacy_shell,
                }],
            }],
        }],
    };
    std::fs::write(&snapshot_path, snap.to_json_pretty().unwrap()).unwrap();

    let upgraded_shell = ShellProfile {
        id: "powershell".to_string(),
        name: "Windows PowerShell".to_string(),
        program: "powershell.exe".to_string(),
        args: vec![
            "-NoLogo".to_string(),
            "-NoExit".to_string(),
            "-Command".to_string(),
            "133;A 133;B 133;C 133;D".to_string(),
        ],
        env: Vec::new(),
    };
    let svc = DaemonService::new(
        DaemonConfig {
            pipe_name: r"\\.\pipe\wmux-test-upgrade".to_string(),
            snapshot_path,
            shells: vec![upgraded_shell.clone()],
        },
        Arc::new(FakePtyBackend::default()),
        Arc::new(RecordingNotifier::default()),
    );

    assert!(svc.restore_snapshot_if_present().await.unwrap());
    let (gui, _) = svc.register_client(ClientKind::Gui, true).await;
    let state = match svc.handle_request(gui, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    let restored_pane = state.panes.iter().find(|p| p.id == pane_id).unwrap();
    assert_eq!(
        restored_pane.shell.args, upgraded_shell.args,
        "restoring a legacy snapshot must refresh built-in shell hooks to the current version"
    );
}

fn make_service_with_blocks(
    dir: &TempDir,
    pty: FakePtyBackend,
    notifier: RecordingNotifier,
    block_settings: DaemonBlockSettings,
) -> DaemonService {
    let config = DaemonConfig {
        pipe_name: r"\\.\pipe\wmux-test".to_string(),
        snapshot_path: dir.path().join("snapshot.json"),
        shells: vec![ShellProfile::default_windows()],
    };
    DaemonService::new_with_block_settings(
        config,
        block_settings,
        Arc::new(pty),
        Arc::new(notifier),
    )
}

#[tokio::test]
async fn stop_and_delete_block_handle_not_found_write_errors_and_force_cancel() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let daemon = make_service(&dir, pty.clone(), RecordingNotifier::default());
    let (gui, mut gui_events) = daemon.register_client(ClientKind::Gui, true).await;
    let rx = gui_events.as_mut().unwrap();

    // 1. Non-existent pane returns explicit not_found errors for Stop / Restart / Delete / GetPaneBlocks.
    let missing_pane = PaneId::new();
    for req in [
        ClientRequest::StopPaneProcess {
            pane_id: missing_pane,
            force: false,
        },
        ClientRequest::StopPaneProcess {
            pane_id: missing_pane,
            force: true,
        },
        ClientRequest::RestartPaneBlock {
            pane_id: missing_pane,
            block_id: None,
        },
        ClientRequest::DeleteBlock {
            pane_id: missing_pane,
            block_id: BlockId(1),
        },
        ClientRequest::GetPaneBlocks {
            pane_id: missing_pane,
        },
    ] {
        match daemon.handle_request(gui, req).await {
            ServerResponse::Error { code, .. } => assert_eq!(code, "not_found"),
            other => panic!("expected not_found error, got {other:?}"),
        }
    }

    let pane_id = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("blocks".to_string()),
                cwd: Some("E:\\repo".to_string()),
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { pane, .. } => pane.id,
        other => panic!("unexpected: {other:?}"),
    };

    // 2. Deleting a non-existent block on an existing pane returns not_found.
    match daemon
        .handle_request(
            gui,
            ClientRequest::DeleteBlock {
                pane_id,
                block_id: BlockId(999),
            },
        )
        .await
    {
        ServerResponse::Error { code, .. } => assert_eq!(code, "not_found"),
        other => panic!("expected block not_found, got {other:?}"),
    }

    // 3. Start a running block via OSC 133;C.
    pty.emit_output(
        pane_id,
        b"\x1b]133;A\x07PS> \x1b]133;B\x07sleep 60\x1b]133;C;cmdline=sleep%2060\x07\r\nworking...\r\n",
    );
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    while rx.try_recv().is_ok() {}

    // 4. Graceful stop propagates PTY write errors instead of swallowing them.
    pty.set_fail_writes(pane_id, true);
    match daemon
        .handle_request(
            gui,
            ClientRequest::StopPaneProcess {
                pane_id,
                force: false,
            },
        )
        .await
    {
        ServerResponse::Error { code, message } => {
            assert_eq!(code, "pty_write_failed");
            assert!(
                message.contains("simulated pty write failure"),
                "original error cause must be preserved: {message}"
            );
        }
        other => panic!("expected pty_write_failed, got {other:?}"),
    }

    // 5. Graceful stop with healthy PTY writes Ctrl+C (`0x03`).
    pty.set_fail_writes(pane_id, false);
    pty.clear_written(pane_id);
    assert_eq!(
        daemon
            .handle_request(
                gui,
                ClientRequest::StopPaneProcess {
                    pane_id,
                    force: false,
                },
            )
            .await,
        ServerResponse::Ack
    );
    assert_eq!(pty.written_bytes(pane_id), vec![0x03]);

    // 6. Force stop marks the active running block as Cancelled and broadcasts BlockUpserted.
    assert_eq!(
        daemon
            .handle_request(
                gui,
                ClientRequest::StopPaneProcess {
                    pane_id,
                    force: true,
                },
            )
            .await,
        ServerResponse::Ack
    );
    let mut saw_cancelled_event = false;
    let mut cancelled_id = None;
    while let Ok(ev) = rx.try_recv() {
        if let ServerEvent::BlockUpserted {
            pane_id: pid,
            block,
        } = ev
            && pid == pane_id
            && block.summary.state == BlockState::Cancelled
        {
            saw_cancelled_event = true;
            cancelled_id = Some(block.summary.id);
        }
    }
    assert!(
        saw_cancelled_event,
        "force stop must mark active block Cancelled and broadcast BlockUpserted"
    );

    let blocks_resp = daemon
        .handle_request(gui, ClientRequest::GetPaneBlocks { pane_id })
        .await;
    match blocks_resp {
        ServerResponse::PaneBlocks {
            blocks,
            active_block,
            ..
        } => {
            assert!(active_block.is_none());
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0].summary.state, BlockState::Cancelled);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 7. Deleting the cancelled block succeeds and emits BlockDeleted.
    let bid = cancelled_id.unwrap();
    assert_eq!(
        daemon
            .handle_request(
                gui,
                ClientRequest::DeleteBlock {
                    pane_id,
                    block_id: bid,
                },
            )
            .await,
        ServerResponse::Ack
    );
    let mut saw_deleted = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            ServerEvent::BlockDeleted {
                pane_id: pid,
                block_id
            } if pid == pane_id && block_id == bid
        ) {
            saw_deleted = true;
        }
    }
    assert!(saw_deleted);
}

#[tokio::test]
async fn restart_pane_block_supports_graceful_stop_and_timeout_fallback() {
    assert_eq!(
        DaemonBlockSettings::default().restart_graceful_timeout_ms,
        1_500,
        "spec requires 1.5s graceful stop timeout before force-kill fallback"
    );

    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let settings = DaemonBlockSettings {
        restart_graceful_timeout_ms: 140,
        ..DaemonBlockSettings::default()
    };
    let daemon = make_service_with_blocks(&dir, pty.clone(), RecordingNotifier::default(), settings);
    let (gui, mut gui_events) = daemon.register_client(ClientKind::Gui, true).await;
    let rx = gui_events.as_mut().unwrap();

    let pane_id = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("restart".to_string()),
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { pane, .. } => pane.id,
        other => panic!("unexpected: {other:?}"),
    };

    // No blocks yet -> RestartPaneBlock returns not_found.
    match daemon
        .handle_request(
            gui,
            ClientRequest::RestartPaneBlock {
                pane_id,
                block_id: None,
            },
        )
        .await
    {
        ServerResponse::Error { code, .. } => assert_eq!(code, "not_found"),
        other => panic!("expected not_found, got {other:?}"),
    }

    // Case A: Running block that stops gracefully upon Ctrl+C.
    pty.emit_output(
        pane_id,
        b"\x1b]133;A\x07PS> \x1b]133;B\x07npm run dev\x1b]133;C;cmdline=npm%20run%20dev\x07\r\nready\r\n",
    );
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    pty.clear_written(pane_id);

    let pty_for_graceful = pty.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(35)).await;
        pty_for_graceful.emit_output(pane_id, b"\x1b]133;D;0\x07\x1b]133;A\x07PS> ");
    });

    assert_eq!(
        daemon
            .handle_request(
                gui,
                ClientRequest::RestartPaneBlock {
                    pane_id,
                    block_id: None,
                },
            )
            .await,
        ServerResponse::Ack
    );
    let written = pty.written_bytes(pane_id);
    assert!(
        written.starts_with(&[0x03]),
        "restart must send Ctrl+C first, got {written:?}"
    );
    assert!(
        written.ends_with(b"npm run dev\r"),
        "restart must re-deliver command cleanly, got {:?}",
        String::from_utf8_lossy(&written)
    );

    // Case B: Running block that ignores Ctrl+C -> hits graceful timeout, marks Cancelled, then re-delivers.
    pty.emit_output(
        pane_id,
        b"\x1b]133;C;cmdline=cargo%20watch\x07\r\nwatching...\r\n",
    );
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    while rx.try_recv().is_ok() {}
    pty.clear_written(pane_id);

    let started = tokio::time::Instant::now();
    assert_eq!(
        daemon
            .handle_request(
                gui,
                ClientRequest::RestartPaneBlock {
                    pane_id,
                    block_id: None,
                },
            )
            .await,
        ServerResponse::Ack
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(120),
        "must wait the full graceful timeout before fallback cancellation"
    );
    let written_fallback = pty.written_bytes(pane_id);
    assert_eq!(written_fallback, b"\x03cargo watch\r");

    let mut saw_cancelled = false;
    while let Ok(ev) = rx.try_recv() {
        if let ServerEvent::BlockUpserted { block, .. } = ev
            && block.summary.command == "cargo watch"
            && block.summary.state == BlockState::Cancelled
        {
            saw_cancelled = true;
        }
    }
    assert!(
        saw_cancelled,
        "timed-out running block must be finalized as Cancelled before re-delivery"
    );
}

#[tokio::test]
async fn get_pane_blocks_guards_against_ipc_frame_size_limit() {
    let dir = TempDir::new().unwrap();
    let pty = FakePtyBackend::default();
    let frame_budget = 6_000usize;
    let settings = DaemonBlockSettings {
        max_blocks_per_pane: 50,
        max_lines_per_pane: 10_000,
        max_ipc_frame_bytes: frame_budget,
        ..DaemonBlockSettings::default()
    };
    let daemon = make_service_with_blocks(&dir, pty.clone(), RecordingNotifier::default(), settings);
    let (gui, _) = daemon.register_client(ClientKind::Gui, false).await;

    let pane_id = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("huge-blocks".to_string()),
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { pane, .. } => pane.id,
        other => panic!("unexpected: {other:?}"),
    };

    // Produce 12 colorful completed blocks whose combined JSON exceeds `frame_budget`.
    for idx in 1..=12 {
        let mut out = format!("\x1b]133;A\x07PS> \x1b]133;B\x07cmd-{idx}\x1b]133;C;cmdline=cmd-{idx}\x07\r\n");
        for line in 0..4 {
            out.push_str(&format!(
                "\x1b[31mR{idx}-{line}\x1b[32mG{idx}-{line}\x1b[34mB{idx}-{line}\x1b[33mY{idx}-{line}\x1b[0m\r\n"
            ));
        }
        out.push_str("\x1b]133;D;0\x07");
        pty.emit_output(pane_id, out.as_bytes());
    }
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    let resp = daemon
        .handle_request(gui, ClientRequest::GetPaneBlocks { pane_id })
        .await;
    let msg = ServerMessage::Response {
        request_id: 42,
        response: resp.clone(),
    };
    let wire = encode_server_message(&msg).expect("guarded PaneBlocks must encode without FrameTooLarge");
    assert!(
        wire.len() - 4 <= frame_budget,
        "encoded payload {} must fit within budget {frame_budget}",
        wire.len() - 4
    );
    match resp {
        ServerResponse::PaneBlocks { blocks, .. } => {
            assert!(!blocks.is_empty(), "must retain at least newest block");
            assert!(
                blocks.len() < 12,
                "oldest blocks should be dropped to stay within budget"
            );
            assert_eq!(
                blocks.last().unwrap().summary.command,
                "cmd-12",
                "newest block must be preserved"
            );
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[cfg(windows)]
#[tokio::test]
async fn process_probe_emits_telemetry_without_redundant_state_changed_broadcasts() {
    let dir = TempDir::new().unwrap();
    let my_pid = std::process::id();
    let pty = FakePtyBackend::with_shell_pid(my_pid);
    let settings = DaemonBlockSettings {
        process_probe_delay_ms: 20,
        process_probe_interval_ms: 40,
        ..DaemonBlockSettings::default()
    };
    let daemon = make_service_with_blocks(&dir, pty.clone(), RecordingNotifier::default(), settings);
    let (gui, mut gui_events) = daemon.register_client(ClientKind::Gui, true).await;
    let rx = gui_events.as_mut().unwrap();

    let pane_id = match daemon
        .handle_request(
            gui,
            ClientRequest::CreateWorkspace {
                name: Some("probe".to_string()),
                cwd: None,
                shell_profile_id: None,
            },
        )
        .await
    {
        ServerResponse::WorkspaceCreated { pane, .. } => pane.id,
        other => panic!("unexpected: {other:?}"),
    };

    pty.emit_output(
        pane_id,
        b"\x1b]133;A\x07PS> \x1b]133;B\x07long-task\x1b]133;C;cmdline=long-task\x07\r\n",
    );
    // Wait until the CommandStarted block event & initial StateChanged are flushed, then clear queue.
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    while rx.try_recv().is_ok() {}

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut telemetry_event = None;
    let mut state_changed_count = 0usize;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_millis(120), rx.recv()).await {
            Ok(Some(ServerEvent::ProcessTelemetryUpdated {
                pane_id: pid,
                block_id,
                telemetry,
            })) if pid == pane_id => {
                telemetry_event = Some((block_id, telemetry));
                // Drain any immediately queued events to catch any piggybacked StateChanged.
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                while let Ok(ev) = rx.try_recv() {
                    if matches!(ev, ServerEvent::StateChanged(_)) {
                        state_changed_count += 1;
                    }
                }
                break;
            }
            Ok(Some(ServerEvent::StateChanged(_))) => {
                state_changed_count += 1;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {}
        }
    }

    let (block_id, telemetry) = telemetry_event.expect("expected ProcessTelemetryUpdated event");
    let telemetry = telemetry.expect("expected non-empty telemetry for current Windows process");
    assert!(telemetry.pid > 0);
    assert!(!telemetry.name.is_empty());
    assert!(
        telemetry.pid == my_pid || telemetry.child_count > 0,
        "telemetry must describe either our process or one of its child processes: {telemetry:?}"
    );
    assert_eq!(
        state_changed_count, 0,
        "process probe loop must NOT broadcast redundant full StateChanged snapshots"
    );

    // Fresh GetState snapshot must still include the updated telemetry on PaneInfo.active_block.
    let state = match daemon.handle_request(gui, ClientRequest::GetState).await {
        ServerResponse::State(s) => s,
        other => panic!("unexpected: {other:?}"),
    };
    let pane = state.panes.iter().find(|p| p.id == pane_id).unwrap();
    let active = pane.active_block.as_ref().expect("active_block present");
    assert_eq!(active.id, block_id);
    assert!(
        active.process.as_ref().is_some_and(|p| p.pid > 0),
        "GetState must expose updated ProcessTelemetry on PaneInfo.active_block"
    );
}
