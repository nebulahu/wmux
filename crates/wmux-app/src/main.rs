use gpui::{
    App, AppContext, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size,
};
use wmux_app::config::AppConfig;
use wmux_app::ui::app_view::WmuxApp;
use wmux_protocol::model::PaneId;

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // Unified binary: if invoked with a CLI subcommand (anything other than empty or `--focus-pane`),
    // run fast headless CLI path without initializing GPU/DirectX.
    let mut focus_pane: Option<PaneId> = None;
    let is_gui_launch = match args.as_slice() {
        [_] => true,
        [_, flag, id] if flag == "--focus-pane" => {
            focus_pane = PaneId::parse(id).ok();
            true
        }
        _ => false,
    };

    if !is_gui_launch {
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

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let config = AppConfig::load_or_create_default();

    Application::new().run(move |cx: &mut App| {
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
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
            let entity = cx.new(|cx| WmuxApp::new(cfg_clone, focus_pane, window, cx));
            window.on_window_should_close(cx, |_, cx| {
                cx.quit();
                true
            });
            entity
        })
        .expect("failed to open wmux window");
    });
}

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
