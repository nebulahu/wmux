use anyhow::Result;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use wmux_cli::client::DaemonClient;
use wmux_protocol::ipc::{
    ClientKind, ClientRequest, DaemonStateSnapshot, ServerEvent, ServerResponse,
};
use wmux_protocol::model::{
    BlockId, CommandBlock, CommandBlockSummary, PaneId, PaneInfo, ProcessTelemetry, ShellProfile,
    TerminalScreen, TerminalScreenDelta, TerminalSearchMatch,
};

static CONNECTED_DAEMON_PID: AtomicU32 = AtomicU32::new(0);
static SHUTDOWN_TRIGGERED: AtomicBool = AtomicBool::new(false);

pub fn last_connected_daemon_pid() -> u32 {
    CONNECTED_DAEMON_PID.load(Ordering::Relaxed)
}

/// Synchronously instructs `wmuxd` to persist `snapshot.json`, terminate every child PTY/shell
/// process tree, and exit `wmuxd.exe` itself. Guarded by an `AtomicBool` so it executes at most
/// once across `WM_CLOSE`, `on_window_closed`, and `main()` exit.
pub fn shutdown_background_daemon_once(enabled: bool) {
    if !enabled {
        return;
    }
    if SHUTDOWN_TRIGGERED.swap(true, Ordering::SeqCst) {
        return;
    }

    let handle = std::thread::Builder::new()
        .name("wmux-exit-cleanup".to_string())
        .spawn(|| {
            let mut daemon_pid = CONNECTED_DAEMON_PID.load(Ordering::Relaxed);
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                let _ = rt.block_on(async {
                    tokio::time::timeout(Duration::from_millis(1200), async {
                        if let Ok(client) =
                            DaemonClient::connect_existing(None, ClientKind::Cli, false).await
                        {
                            if let Ok(ServerResponse::Status(st)) =
                                client.request(ClientRequest::DaemonStatus).await
                            {
                                daemon_pid = st.pid;
                            }
                            let _ = client.request(ClientRequest::ShutdownDaemon).await;
                        }
                    })
                    .await
                });
            }

            if daemon_pid != 0 && daemon_pid != std::process::id() {
                let deadline = Instant::now() + Duration::from_millis(350);
                while Instant::now() < deadline {
                    if !crate::ui::win32_window::is_process_alive(daemon_pid) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                // Force-sweep daemon + any surviving descendants if still alive after graceful window.
                crate::ui::win32_window::terminate_process_tree(daemon_pid);
            }
        });

    if let Ok(h) = handle {
        let _ = h.join();
    }
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum DaemonUpdate {
    Connected {
        state: DaemonStateSnapshot,
        shells: Vec<ShellProfile>,
    },
    StateChanged(DaemonStateSnapshot),
    ScreenUpdated(TerminalScreen),
    ScreenDelta(TerminalScreenDelta),
    ActivatePane(PaneId),
    OpenEditor {
        path: String,
        line: Option<usize>,
    },
    PaneCreated(PaneInfo),
    CapturedPane {
        pane_id: PaneId,
        text: String,
    },
    SearchResults {
        pane_id: PaneId,
        matches: Vec<TerminalSearchMatch>,
        truncated: bool,
        error: Option<String>,
    },
    PaneCommandFinished {
        pane_id: PaneId,
        exit_code: Option<i32>,
    },
    PaneBlocks {
        pane_id: PaneId,
        blocks: Vec<CommandBlock>,
        active_block: Option<CommandBlockSummary>,
    },
    BlockUpserted {
        pane_id: PaneId,
        block: CommandBlock,
    },
    BlockDeleted {
        pane_id: PaneId,
        block_id: BlockId,
    },
    ProcessTelemetryUpdated {
        pane_id: PaneId,
        block_id: BlockId,
        telemetry: Option<ProcessTelemetry>,
    },
    Disconnected(String),
}

#[derive(Clone)]
pub struct DaemonBridge {
    req_tx: mpsc::UnboundedSender<ClientRequest>,
}

impl DaemonBridge {
    pub fn start(
        focus_pane: Option<PaneId>,
        default_shell: Option<String>,
        default_cwd: Option<String>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<DaemonUpdate>)> {
        let (req_tx, mut req_rx) = mpsc::unbounded_channel::<ClientRequest>();
        let (ui_tx, ui_rx) = mpsc::unbounded_channel::<DaemonUpdate>();

        std::thread::Builder::new()
            .name("wmux-ipc-bridge".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = ui_tx.send(DaemonUpdate::Disconnected(err.to_string()));
                        return;
                    }
                };

                rt.block_on(async move {
                    let mut client =
                        match DaemonClient::connect_or_spawn(None, ClientKind::Gui, true).await {
                            Ok(c) => c,
                            Err(err) => {
                                let _ = ui_tx.send(DaemonUpdate::Disconnected(format!("{err:#}")));
                                return;
                            }
                        };

                    if let Ok(ServerResponse::Status(st)) =
                        client.request(ClientRequest::DaemonStatus).await
                    {
                        CONNECTED_DAEMON_PID.store(st.pid, Ordering::Relaxed);
                    }

                    let shells = match client.request(ClientRequest::ListShellProfiles).await {
                        Ok(ServerResponse::ShellProfiles { profiles }) => profiles,
                        _ => Vec::new(),
                    };

                    let mut state = match client.request(ClientRequest::GetState).await {
                        Ok(ServerResponse::State(s)) => s,
                        _ => DaemonStateSnapshot {
                            active_top_tab: None,
                            top_tabs: Vec::new(),
                            active_workspace: None,
                            workspaces: Vec::new(),
                            panes: Vec::new(),
                        },
                    };

                    // Ensure at least one workspace exists on first clean launch.
                    if state.workspaces.is_empty() {
                        let _ = client
                            .request(ClientRequest::CreateWorkspace {
                                name: None,
                                cwd: default_cwd,
                                shell_profile_id: default_shell,
                            })
                            .await;
                        if let Ok(ServerResponse::State(s)) =
                            client.request(ClientRequest::GetState).await
                        {
                            state = s;
                        }
                    } else if let Some(pid) = focus_pane {
                        if let Ok(ServerResponse::State(s)) =
                            client.request(ClientRequest::FocusPane { pane_id: pid }).await
                        {
                            state = s;
                        }
                    } else if let Some(active_ws) = state.active_workspace {
                        // Wake active workspace lazily if restored from cross-reboot snapshot.
                        if let Ok(ServerResponse::State(s)) = client
                            .request(ClientRequest::FocusWorkspace {
                                workspace_id: active_ws,
                            })
                            .await
                        {
                            state = s;
                        }
                    }

                    let _ = ui_tx.send(DaemonUpdate::Connected {
                        state: state.clone(),
                        shells,
                    });

                    // Request initial screen snapshots and block history for all active panes.
                    for pane in &state.panes {
                        if let Ok(ServerResponse::Screen(screen)) = client
                            .request(ClientRequest::GetScreen { pane_id: pane.id })
                            .await
                        {
                            let _ = ui_tx.send(DaemonUpdate::ScreenUpdated(screen));
                        }
                        if let Ok(ServerResponse::PaneBlocks {
                            pane_id,
                            blocks,
                            active_block,
                        }) = client
                            .request(ClientRequest::GetPaneBlocks { pane_id: pane.id })
                            .await
                        {
                            let _ = ui_tx.send(DaemonUpdate::PaneBlocks {
                                pane_id,
                                blocks,
                                active_block,
                            });
                        }
                    }

                    let mut events_rx = client.take_events_receiver();
                    let ui_tx_events = ui_tx.clone();
                    let ev_task = tokio::spawn(async move {
                        if let Some(mut rx) = events_rx.take() {
                            while let Some(ev) = rx.recv().await {
                                match ev {
                                    ServerEvent::StateChanged(s) => {
                                        let _ = ui_tx_events.send(DaemonUpdate::StateChanged(s));
                                    }
                                    ServerEvent::ScreenUpdated(scr) => {
                                        let _ = ui_tx_events.send(DaemonUpdate::ScreenUpdated(scr));
                                    }
                                    ServerEvent::ScreenDelta(delta) => {
                                        let _ = ui_tx_events.send(DaemonUpdate::ScreenDelta(delta));
                                    }
                                    ServerEvent::ActivatePane { pane_id, .. } => {
                                        let _ = ui_tx_events.send(DaemonUpdate::ActivatePane(pane_id));
                                    }
                                    ServerEvent::OpenEditor { path, line, .. } => {
                                        let _ = ui_tx_events
                                            .send(DaemonUpdate::OpenEditor { path, line });
                                    }
                                    ServerEvent::PaneCommandFinished { pane_id, exit_code } => {
                                        let _ = ui_tx_events.send(
                                            DaemonUpdate::PaneCommandFinished {
                                                pane_id,
                                                exit_code,
                                            },
                                        );
                                    }
                                    ServerEvent::BlockUpserted { pane_id, block } => {
                                        let _ = ui_tx_events
                                            .send(DaemonUpdate::BlockUpserted { pane_id, block });
                                    }
                                    ServerEvent::BlockDeleted { pane_id, block_id } => {
                                        let _ = ui_tx_events
                                            .send(DaemonUpdate::BlockDeleted { pane_id, block_id });
                                    }
                                    ServerEvent::ProcessTelemetryUpdated {
                                        pane_id,
                                        block_id,
                                        telemetry,
                                    } => {
                                        let _ = ui_tx_events.send(
                                            DaemonUpdate::ProcessTelemetryUpdated {
                                                pane_id,
                                                block_id,
                                                telemetry,
                                            },
                                        );
                                    }
                                    ServerEvent::Notification(_) => {}
                                }
                            }
                        }
                    });

                    while let Some(req) = req_rx.recv().await {
                        match client.request(req).await {
                            Ok(ServerResponse::Screen(scr)) => {
                                let _ = ui_tx.send(DaemonUpdate::ScreenUpdated(scr));
                            }
                            Ok(ServerResponse::State(s)) => {
                                let _ = ui_tx.send(DaemonUpdate::StateChanged(s));
                            }
                            Ok(ServerResponse::PaneCreated { pane }) => {
                                let pane_id = pane.id;
                                let _ = ui_tx.send(DaemonUpdate::PaneCreated(pane));
                                if let Ok(ServerResponse::Screen(scr)) = client
                                    .request(ClientRequest::GetScreen { pane_id })
                                    .await
                                {
                                    let _ = ui_tx.send(DaemonUpdate::ScreenUpdated(scr));
                                }
                            }
                            Ok(ServerResponse::CapturedText { pane_id, text }) => {
                                let _ = ui_tx.send(DaemonUpdate::CapturedPane { pane_id, text });
                            }
                            Ok(ServerResponse::SearchResults {
                                pane_id,
                                matches,
                                truncated,
                                error,
                            }) => {
                                let _ = ui_tx.send(DaemonUpdate::SearchResults {
                                    pane_id,
                                    matches,
                                    truncated,
                                    error,
                                });
                            }
                            Ok(ServerResponse::PaneBlocks {
                                pane_id,
                                blocks,
                                active_block,
                            }) => {
                                let _ = ui_tx.send(DaemonUpdate::PaneBlocks {
                                    pane_id,
                                    blocks,
                                    active_block,
                                });
                            }
                            Ok(ServerResponse::WorkspaceCreated { pane, .. })
                            | Ok(ServerResponse::TabCreated { pane, .. })
                            | Ok(ServerResponse::DirectoryOpened { pane, .. }) => {
                                if let Ok(ServerResponse::Screen(scr)) = client
                                    .request(ClientRequest::GetScreen { pane_id: pane.id })
                                    .await
                                {
                                    let _ = ui_tx.send(DaemonUpdate::ScreenUpdated(scr));
                                }
                            }
                            Ok(_) => {}
                            Err(err) => {
                                let _ = ui_tx.send(DaemonUpdate::Disconnected(format!("{err:#}")));
                                break;
                            }
                        }
                    }

                    ev_task.abort();
                });
            })?;

        Ok((Self { req_tx }, ui_rx))
    }

    pub fn send(&self, request: ClientRequest) {
        let _ = self.req_tx.send(request);
    }

    pub fn clone_sender(&self) -> mpsc::UnboundedSender<ClientRequest> {
        self.req_tx.clone()
    }
}
