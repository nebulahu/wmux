use std::path::PathBuf;
use std::sync::Arc;
use wmux_protocol::model::{NotificationRecord, PaneId, TabId, WorkspaceId};

pub type ActivationCallback = Arc<dyn Fn(WorkspaceId, TabId, PaneId) + Send + Sync>;

pub trait Notifier: Send + Sync {
    fn notify(&self, record: &NotificationRecord);
}

#[derive(Default)]
pub struct NoopNotifier;

impl Notifier for NoopNotifier {
    fn notify(&self, _record: &NotificationRecord) {}
}

pub struct WindowsToastNotifier {
    app_id: String,
    gui_exe: Option<PathBuf>,
    on_activate: Option<ActivationCallback>,
}

impl WindowsToastNotifier {
    pub fn new(gui_exe: Option<PathBuf>, on_activate: Option<ActivationCallback>) -> Self {
        let app_id = register_hkcu_aumid().unwrap_or_else(|| {
            // Fallback AUMID built into Windows so toasts still display during unpackaged dev runs.
            tauri_winrt_notification::Toast::POWERSHELL_APP_ID.to_string()
        });
        Self {
            app_id,
            gui_exe,
            on_activate,
        }
    }
}

#[cfg(windows)]
fn register_hkcu_aumid() -> Option<String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let aumid = "wmux.Desktop.App";
    let status = Command::new("reg")
        .args([
            "add",
            &format!(r"HKCU\Software\Classes\AppUserModelId\{aumid}"),
            "/v",
            "DisplayName",
            "/t",
            "REG_SZ",
            "/d",
            "wmux",
            "/f",
        ])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if status.status.success() {
        Some(aumid.to_string())
    } else {
        None
    }
}

#[cfg(not(windows))]
fn register_hkcu_aumid() -> Option<String> {
    None
}

impl Notifier for WindowsToastNotifier {
    #[cfg(windows)]
    fn notify(&self, record: &NotificationRecord) {
        use std::os::windows::process::CommandExt;
        use tauri_winrt_notification::{Duration, Sound, Toast};

        let ws_id = record.workspace_id;
        let tab_id = record.tab_id;
        let pane_id = record.pane_id;
        let gui_exe = self.gui_exe.clone();
        let on_activate = self.on_activate.clone();

        let title = if record.title.is_empty() {
            "wmux".to_string()
        } else {
            record.title.clone()
        };
        let body = record.body.clone();

        let _ = Toast::new(&self.app_id)
            .title(&title)
            .text1(&body)
            .sound(Some(Sound::Default))
            .duration(Duration::Short)
            .on_activated(move |_arg| {
                if let Some(cb) = &on_activate {
                    cb(ws_id, tab_id, pane_id);
                }
                if let Some(exe) = &gui_exe
                    && exe.exists()
                {
                    const DETACHED_PROCESS: u32 = 0x0000_0008;
                    let _ = std::process::Command::new(exe)
                        .args(["--focus-pane", &pane_id.to_string()])
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .creation_flags(DETACHED_PROCESS)
                        .spawn();
                }
                Ok(())
            })
            .show();
    }

    #[cfg(not(windows))]
    fn notify(&self, _record: &NotificationRecord) {}
}
