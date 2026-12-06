//! Background session daemon library embedded directly into the single `wmux.exe` binary
//! (ConPTY hosting, terminal state machine, Named Pipe IPC, notifications).

pub mod git;
pub mod notify;
pub mod pipe_server;
pub mod pty;
pub mod shells;
pub mod state;
pub mod terminal;

use anyhow::Result;
use notify::{ActivationCallback, WindowsToastNotifier};
use pipe_server::spawn_pipe_server;
use pty::ConPtyBackend;
use shells::detect_shells;
use state::{DaemonConfig, DaemonService};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use wmux_protocol::ipc::default_pipe_name;

fn app_data_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wmux")
}

fn current_wmux_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
    let s = resolved.to_string_lossy();
    let clean = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        resolved
    };
    clean.is_file().then_some(clean)
}

/// Runs the headless background session daemon loop (invoked internally via `wmux __daemon`).
pub async fn run_daemon() -> Result<()> {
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
        current_wmux_exe(),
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
    tracing::info!("wmux background daemon listening on {pipe_name}");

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
