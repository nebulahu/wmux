use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tokio::sync::mpsc;
use wmux_daemon::notify::Notifier;
use wmux_daemon::pty::{PtyBackend, PtyEvent, PtyHandle, PtySpawnRequest};
use wmux_daemon::state::{DaemonConfig, DaemonService};
use wmux_protocol::ipc::{ClientKind, ClientRequest, ServerResponse};
use wmux_protocol::layout::{Direction, SplitAxis};
use wmux_protocol::model::{AgentStatus, NotificationRecord, PaneId, PaneLifecycle, ShellProfile};

struct FakePtyHandle {
    written: Arc<Mutex<Vec<u8>>>,
    resized: Arc<Mutex<Vec<(u16, u16)>>>,
    killed: Arc<Mutex<bool>>,
}

impl PtyHandle for FakePtyHandle {
    fn write(&self, data: &[u8]) -> anyhow::Result<()> {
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
}

#[derive(Clone, Default)]
struct FakePtyBackend {
    senders: Arc<Mutex<HashMap<PaneId, mpsc::UnboundedSender<PtyEvent>>>>,
    spawned: Arc<Mutex<Vec<PtySpawnRequest>>>,
}

impl FakePtyBackend {
    fn emit_output(&self, pane_id: PaneId, bytes: &[u8]) {
        let tx = self.senders.lock().unwrap().get(&pane_id).cloned().unwrap();
        tx.send(PtyEvent::Output(bytes.to_vec())).unwrap();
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
        self.senders.lock().unwrap().insert(req.pane_id, tx);
        self.spawned.lock().unwrap().push(req);
        let handle = FakePtyHandle {
            written: Arc::new(Mutex::new(Vec::new())),
            resized: Arc::new(Mutex::new(Vec::new())),
            killed: Arc::new(Mutex::new(false)),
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
