use anyhow::Result;
use tokio::sync::mpsc;
use wmux_cli::client::DaemonClient;
use wmux_protocol::ipc::{
    ClientKind, ClientRequest, DaemonStateSnapshot, ServerEvent, ServerResponse,
};
use wmux_protocol::model::{PaneId, ShellProfile, TerminalScreen};

#[derive(Debug)]
pub enum DaemonUpdate {
    Connected {
        state: DaemonStateSnapshot,
        shells: Vec<ShellProfile>,
    },
    StateChanged(DaemonStateSnapshot),
    ScreenUpdated(TerminalScreen),
    ActivatePane(PaneId),
    OpenEditor {
        path: String,
        line: Option<usize>,
    },
    Disconnected(String),
}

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

                    // Request initial screen snapshots for all active panes.
                    for pane in &state.panes {
                        if let Ok(ServerResponse::Screen(screen)) = client
                            .request(ClientRequest::GetScreen { pane_id: pane.id })
                            .await
                        {
                            let _ = ui_tx.send(DaemonUpdate::ScreenUpdated(screen));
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
                                    ServerEvent::ActivatePane { pane_id, .. } => {
                                        let _ = ui_tx_events.send(DaemonUpdate::ActivatePane(pane_id));
                                    }
                                    ServerEvent::OpenEditor { path, line, .. } => {
                                        let _ = ui_tx_events
                                            .send(DaemonUpdate::OpenEditor { path, line });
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
                                if let Ok(ServerResponse::Screen(scr)) = client
                                    .request(ClientRequest::GetScreen { pane_id: pane.id })
                                    .await
                                {
                                    let _ = ui_tx.send(DaemonUpdate::ScreenUpdated(scr));
                                }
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
