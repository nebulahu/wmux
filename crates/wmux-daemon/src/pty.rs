use anyhow::{Context, Result};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use wmux_protocol::model::{PaneId, ShellProfile, TabId, WorkspaceId};

#[derive(Debug, Clone)]
pub struct PtySpawnRequest {
    pub workspace_id: WorkspaceId,
    pub tab_id: TabId,
    pub pane_id: PaneId,
    pub pipe_name: String,
    pub shell: ShellProfile,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone)]
pub enum PtyEvent {
    Output(Vec<u8>),
    Exited(Option<i32>),
}

pub trait PtyHandle: Send + Sync {
    fn write(&self, data: &[u8]) -> Result<()>;
    fn resize(&self, cols: u16, rows: u16) -> Result<()>;
    fn kill(&self) -> Result<()>;
}

pub trait PtyBackend: Send + Sync {
    fn spawn(
        &self,
        req: PtySpawnRequest,
    ) -> Result<(Box<dyn PtyHandle>, mpsc::UnboundedReceiver<PtyEvent>)>;
}

struct ConPtyHandle {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    killer: Arc<Mutex<Box<dyn ChildKiller + Send + Sync>>>,
}

impl PtyHandle for ConPtyHandle {
    fn write(&self, data: &[u8]) -> Result<()> {
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| anyhow::anyhow!("pty writer poisoned"))?;
        writer.write_all(data)?;
        writer.flush()?;
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let master = self
            .master
            .lock()
            .map_err(|_| anyhow::anyhow!("pty master poisoned"))?;
        if let Some(m) = master.as_ref() {
            m.resize(PtySize {
                rows: rows.max(1),
                cols: cols.max(2),
                pixel_width: 0,
                pixel_height: 0,
            })?;
        }
        Ok(())
    }

    fn kill(&self) -> Result<()> {
        if let Ok(mut killer) = self.killer.lock() {
            let _ = killer.kill();
        }
        if let Ok(mut master) = self.master.lock() {
            master.take();
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct ConPtyBackend;

impl ConPtyBackend {
    pub fn new() -> Self {
        Self
    }
}

impl PtyBackend for ConPtyBackend {
    fn spawn(
        &self,
        req: PtySpawnRequest,
    ) -> Result<(Box<dyn PtyHandle>, mpsc::UnboundedReceiver<PtyEvent>)> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: req.rows.max(1),
                cols: req.cols.max(2),
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to open native ConPTY")?;

        let mut cmd = CommandBuilder::new(&req.shell.program);
        for arg in &req.shell.args {
            cmd.arg(arg);
        }
        if let Some(cwd) = &req.cwd
            && std::path::Path::new(cwd).exists()
        {
            cmd.cwd(cwd);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("WMUX_PANE_ID", req.pane_id.to_string());
        cmd.env("WMUX_TAB_ID", req.tab_id.to_string());
        cmd.env("WMUX_WORKSPACE_ID", req.workspace_id.to_string());
        cmd.env("WMUX_PIPE", &req.pipe_name);
        for (k, v) in &req.shell.env {
            cmd.env(k, v);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("failed to spawn shell {}", req.shell.program))?;
        drop(pair.slave);

        let killer = child.clone_killer();
        let mut reader = pair
            .master
            .try_clone_reader()
            .context("failed to clone PTY reader")?;
        let writer = pair
            .master
            .take_writer()
            .context("failed to take PTY writer")?;

        let master = Arc::new(Mutex::new(Some(pair.master)));
        let exit_code_slot: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::unbounded_channel();

        // Dedicated child waiter thread: on Windows ConPTY, the output pipe stays open until
        // `ClosePseudoConsole` (dropping MasterPty) is invoked after child exit.
        let master_for_waiter = Arc::clone(&master);
        let exit_for_waiter = Arc::clone(&exit_code_slot);
        std::thread::Builder::new()
            .name(format!("wmux-wait-{}", req.pane_id.short()))
            .spawn(move || {
                let code = child.wait().ok().map(|s| s.exit_code() as i32);
                if let Ok(mut slot) = exit_for_waiter.lock() {
                    *slot = code;
                }
                // Give ConPTY a brief drain window to flush final output bytes before closing.
                std::thread::sleep(std::time::Duration::from_millis(60));
                if let Ok(mut m) = master_for_waiter.lock() {
                    m.take();
                }
            })
            .context("failed to spawn PTY waiter thread")?;

        let exit_for_reader = Arc::clone(&exit_code_slot);
        std::thread::Builder::new()
            .name(format!("wmux-pty-{}", req.pane_id.short()))
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx.send(PtyEvent::Output(buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let code = exit_for_reader.lock().ok().and_then(|s| *s);
                let _ = tx.send(PtyEvent::Exited(code));
            })
            .context("failed to spawn PTY reader thread")?;

        let handle = ConPtyHandle {
            writer: Arc::new(Mutex::new(writer)),
            master,
            killer: Arc::new(Mutex::new(killer)),
        };
        Ok((Box::new(handle), rx))
    }
}
