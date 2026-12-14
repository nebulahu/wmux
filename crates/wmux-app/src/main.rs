#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use gpui::{
    App, AppContext, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size,
};
use wmux_app::config::AppConfig;
use wmux_app::ui::app_view::WmuxApp;
use wmux_app::ui::bridge::shutdown_background_daemon_once;
use wmux_app::ui::icons::WmuxAssets;
use wmux_app::ui::win32_window;
use wmux_cli::client::DaemonClient;
use wmux_cli::commands::resolve_open_directory_arg;
use wmux_protocol::ipc::{ClientKind, ClientRequest, ServerResponse};
use wmux_protocol::model::PaneId;

fn main() {
    install_crash_log_panic_hook();
    let args: Vec<String> = std::env::args().collect();

    // Single-binary internal daemon mode (`wmux __daemon`): hosts ConPTY sessions,
    // Named Pipe IPC, and snapshots headlessly without initializing GPUI/DirectX.
    if matches!(args.as_slice(), [_, flag] if flag == "__daemon") {
        detach_console_if_launched_directly();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to start wmux daemon tokio runtime");
        if let Err(err) = rt.block_on(wmux_daemon::run_daemon()) {
            eprintln!("wmux daemon error: {err:#}");
            std::process::exit(1);
        }
        return;
    }

    // Unified single binary (`wmux.exe`):
    // - No args or `--focus-pane <id>`: launch GUI window
    // - `--open-dir <path>` (invoked by Windows Explorer right-click): merge into an existing
    //   GUI window if one is open, or launch this GUI window directly focused on the new tab
    // - `__daemon`: internal background session server
    // - Any other args: fast headless CLI path without initializing GPU/DirectX
    let mut focus_pane: Option<PaneId> = None;
    let mut open_dir_target: Option<String> = None;
    let is_gui_launch = match args.as_slice() {
        [_] => true,
        [_, flag, id] if flag == "--focus-pane" => {
            focus_pane = PaneId::parse(id).ok();
            true
        }
        [_, flag, raw_dir] if flag == "--open-dir" => {
            open_dir_target = Some(resolve_open_directory_arg(raw_dir));
            true
        }
        _ => false,
    };

    if !is_gui_launch {
        attach_parent_console_for_cli();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to start CLI tokio runtime");
        match rt.block_on(wmux_cli::commands::run_cli(args)) {
            Ok(out) => {
                if !out.is_empty() {
                    println!("{out}");
                }
                return;
            }
            Err(err) => {
                eprintln!("error: {err:#}");
                std::process::exit(1);
            }
        }
    }

    detach_console_if_launched_directly();
    wmux_cli::self_update::cleanup_stale_update_artifacts();

    let config = AppConfig::load_or_create_default();

    if let Some(dir) = open_dir_target {
        win32_window::allow_any_foreground_window();
        let default_shell = config.default_shell.clone();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to start open-dir runtime");
        let merged = rt.block_on(async move {
            let client = DaemonClient::connect_or_spawn(None, ClientKind::Cli, false).await?;
            match client
                .request(ClientRequest::OpenDirectory {
                    cwd: dir,
                    shell_profile_id: default_shell,
                })
                .await?
            {
                ServerResponse::DirectoryOpened {
                    pane,
                    gui_already_open,
                    ..
                } => Ok::<(PaneId, bool), anyhow::Error>((pane.id, gui_already_open)),
                ServerResponse::Error { code, message } => {
                    anyhow::bail!("[{code}] {message}")
                }
                other => anyhow::bail!("unexpected daemon response: {other:?}"),
            }
        });
        match merged {
            Ok((_, true)) => {
                // Existing wmux GUI window received the new Tab + Workspace and brought itself forward.
                return;
            }
            Ok((pane_id, false)) => {
                focus_pane = Some(pane_id);
            }
            Err(err) => {
                eprintln!("failed to open directory in wmux: {err:#}");
            }
        }
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let close_all_on_exit = !config.keep_daemon_on_close;

    Application::new().with_assets(WmuxAssets).run(move |cx: &mut App| {
        cx.on_window_closed(move |cx| {
            if cx.windows().is_empty() {
                shutdown_background_daemon_once(close_all_on_exit);
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(1280.0), px(820.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(640.0), px(420.0))),
            titlebar: Some(TitlebarOptions {
                title: Some("wmux".into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            focus: true,
            show: true,
            ..Default::default()
        };

        let cfg_clone = config.clone();
        cx.open_window(options, move |window, cx| {
            win32_window::register_main_window(window);
            let entity = cx.new(|cx| WmuxApp::new(cfg_clone, focus_pane, window, cx));
            window.on_window_should_close(cx, move |_, cx| {
                shutdown_background_daemon_once(close_all_on_exit);
                cx.quit();
                true
            });
            entity
        })
        .expect("failed to open wmux window");
    });

    shutdown_background_daemon_once(close_all_on_exit);
}

#[cfg(windows)]
fn attach_parent_console_for_cli() {
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_parent_console_for_cli() {}

/// If `wmux.exe` was double-clicked from Explorer (sole owner of a newly created console window),
/// release that blank console window immediately while keeping CLI output intact when launched
/// from PowerShell / Windows Terminal.
#[cfg(windows)]
fn detach_console_if_launched_directly() {
    unsafe extern "system" {
        fn GetConsoleProcessList(lpdw_process_list: *mut u32, dw_process_count: u32) -> u32;
        fn FreeConsole() -> i32;
    }
    let mut pids = [0u32; 2];
    let count = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), 2) };
    if count == 1 {
        unsafe {
            FreeConsole();
        }
    }
}

#[cfg(not(windows))]
fn detach_console_if_launched_directly() {}

/// Persists uncaught panics to `%APPDATA%\wmux\crash.log` so crashes in detached GUI/daemon
/// processes leave actionable diagnostics instead of vanishing silently.
fn install_crash_log_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(dir) = dirs::config_dir().map(|d| d.join("wmux")) {
            let _ = std::fs::create_dir_all(&dir);
            let log_path = dir.join("crash.log");
            if let Ok(meta) = std::fs::metadata(&log_path)
                && meta.len() > 1024 * 1024
            {
                let _ = std::fs::remove_file(&log_path);
            }
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                use std::io::Write;
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let thread_name = std::thread::current()
                    .name()
                    .unwrap_or("unnamed")
                    .to_string();
                let bt = std::backtrace::Backtrace::capture();
                let _ = writeln!(
                    f,
                    "[{secs}] wmux v{} pid={} thread={thread_name} panic: {info}\n{bt}\n",
                    env!("CARGO_PKG_VERSION"),
                    std::process::id(),
                );
            }
        }
        prev(info);
    }));
}
