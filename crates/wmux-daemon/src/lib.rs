//! Background session daemon library embedded directly into the single `wmux.exe` binary
//! (ConPTY hosting, terminal state machine, Named Pipe IPC, notifications).

pub mod blocks;
pub mod git;
pub mod notify;
pub mod pipe_server;
pub mod process_probe;
pub mod pty;
pub mod shells;
pub mod state;
pub mod terminal;

use anyhow::Result;
use notify::{ActivationCallback, WindowsToastNotifier};
use pipe_server::spawn_pipe_server;
use pty::ConPtyBackend;
use shells::detect_shells;
use state::{DaemonBlockSettings, DaemonConfig, DaemonService};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use wmux_protocol::ipc::default_pipe_name;

fn app_data_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wmux")
}

/// Parses `[blocks]` runtime retention & process-probe limits from `config.toml`
/// without pulling a TOML parser crate into `wmux-daemon`, clamping values into safe bounds.
pub fn load_daemon_block_settings(config_path: &Path) -> DaemonBlockSettings {
    let Ok(raw) = std::fs::read_to_string(config_path) else {
        return DaemonBlockSettings::default();
    };
    parse_daemon_block_settings_toml(&raw)
}

fn parse_daemon_block_settings_toml(raw: &str) -> DaemonBlockSettings {
    let mut settings = DaemonBlockSettings::default();
    let mut in_blocks_section = false;
    for line in raw.lines() {
        let no_comment = line.split('#').next().unwrap_or("").trim();
        if no_comment.is_empty() {
            continue;
        }
        if no_comment.starts_with('[') {
            in_blocks_section = no_comment.eq_ignore_ascii_case("[blocks]");
            continue;
        }
        if !in_blocks_section {
            continue;
        }
        let Some((key, val)) = no_comment.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim().replace('_', "");
        match key {
            "max_blocks_per_pane" => {
                if let Ok(v) = val.parse::<usize>() {
                    settings.max_blocks_per_pane = v.clamp(1, 5_000);
                }
            }
            "max_lines_per_pane" => {
                if let Ok(v) = val.parse::<usize>() {
                    settings.max_lines_per_pane = v.clamp(100, 500_000);
                }
            }
            "process_probe_delay_ms" => {
                if let Ok(v) = val.parse::<u64>() {
                    settings.process_probe_delay_ms = v.clamp(250, 60_000);
                }
            }
            _ => {}
        }
    }
    settings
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
    let block_settings = load_daemon_block_settings(&data_dir.join("config.toml"));
    let service = DaemonService::new_with_block_settings(
        DaemonConfig {
            pipe_name: pipe_name.clone(),
            snapshot_path,
            shells,
        },
        block_settings,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_clamps_blocks_section_from_config_toml() {
        let parsed = parse_daemon_block_settings_toml(
            r#"
            font_size = 14.0

            [ai]
            max_blocks_per_pane = 999

            [blocks]
            enabled_by_default = true
            max_blocks_per_pane = 350 # inline comment
            max_lines_per_pane = 25_000
            process_probe_delay_ms = 3500

            [keybindings]
            max_lines_per_pane = 500
            "#,
        );
        assert_eq!(parsed.max_blocks_per_pane, 350);
        assert_eq!(parsed.max_lines_per_pane, 25_000);
        assert_eq!(parsed.process_probe_delay_ms, 3_500);

        let clamped = parse_daemon_block_settings_toml(
            r#"
            [blocks]
            max_blocks_per_pane = 0
            max_lines_per_pane = 10
            process_probe_delay_ms = 5
            "#,
        );
        assert_eq!(clamped.max_blocks_per_pane, 1);
        assert_eq!(clamped.max_lines_per_pane, 100);
        assert_eq!(clamped.process_probe_delay_ms, 250);
    }
}
