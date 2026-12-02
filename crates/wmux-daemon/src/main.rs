#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Result;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use wmux_daemon::notify::{ActivationCallback, WindowsToastNotifier};
use wmux_daemon::pipe_server::spawn_pipe_server;
use wmux_daemon::pty::ConPtyBackend;
use wmux_daemon::shells::detect_shells;
use wmux_daemon::state::{DaemonConfig, DaemonService};
use wmux_protocol::ipc::default_pipe_name;

fn app_data_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wmux")
}

fn find_sibling_gui_exe() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    let candidate = current.parent()?.join("wmux.exe");
    if candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let pipe_name = std::env::var("WMUX_PIPE").unwrap_or_else(|_| default_pipe_name());
    let data_dir = app_data_dir();
    let snapshot_path = std::env::var("WMUX_SNAPSHOT_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| data_dir.join("snapshot.json"));
    let shells = detect_shells();

    let service_slot: Arc<OnceLock<DaemonService>> = Arc::new(OnceLock::new());
    let rt_handle = tokio::runtime::Handle::current();
    let slot_for_cb = Arc::clone(&service_slot);
    let on_activate: ActivationCallback = Arc::new(move |ws_id, tab_id, pane_id| {
        if let Some(svc) = slot_for_cb.get().cloned() {
            rt_handle.spawn(async move {
                svc.focus_pane_from_toast(ws_id, tab_id, pane_id).await;
            });
        }
    });

    let notifier = Arc::new(WindowsToastNotifier::new(
        find_sibling_gui_exe(),
        Some(on_activate),
    ));
    let pty_backend = Arc::new(ConPtyBackend::new());
    let service = DaemonService::new(
        DaemonConfig {
            pipe_name: pipe_name.clone(),
            snapshot_path,
            shells,
        },
        pty_backend,
        notifier,
    );
    let _ = service_slot.set(service.clone());

    if let Err(err) = service.restore_snapshot_if_present().await {
        tracing::warn!("failed to restore previous snapshot: {err:#}");
    }

    let server_handle = spawn_pipe_server(pipe_name.clone(), service.clone())?;
    tracing::info!("wmuxd listening on {pipe_name}");

    let shutdown = service.shutdown_signal();
    tokio::select! {
        _ = server_handle => {}
        _ = shutdown.notified() => {}
        _ = tokio::signal::ctrl_c() => {}
    }

    let _ = service.save_snapshot().await;
    service.terminate_all_ptys().await;
    std::process::exit(0);
}
