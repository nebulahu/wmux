use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::{Mutex, mpsc, oneshot};
use wmux_protocol::ipc::{
    ClientEnvelope, ClientKind, ClientRequest, FrameDecoder, PROTOCOL_VERSION, ServerEvent,
    ServerMessage, ServerResponse, default_pipe_name, encode_frame,
};

pub struct DaemonClient {
    next_id: AtomicU64,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<ServerResponse>>>>,
    events_rx: Option<mpsc::UnboundedReceiver<ServerEvent>>,
}

impl DaemonClient {
    pub fn resolve_pipe_name() -> String {
        std::env::var("WMUX_PIPE").unwrap_or_else(|_| default_pipe_name())
    }

    /// Connects to an already running `wmuxd`, automatically upgrading any stale older `wmuxd`
    /// instance in the background, or spawns `wmuxd.exe` if missing.
    pub async fn connect_or_spawn(
        pipe_name: Option<String>,
        client_kind: ClientKind,
        subscribe_events: bool,
    ) -> Result<Self> {
        let pipe = pipe_name.unwrap_or_else(Self::resolve_pipe_name);
        if let Ok(stream) = open_pipe_with_retry(&pipe, 3).await {
            let client = Self::from_pipe(stream, subscribe_events);
            if client
                .request(ClientRequest::Hello {
                    client_kind,
                    subscribe_events,
                })
                .await
                .is_ok()
            {
                let version_matches = matches!(
                    client.request(ClientRequest::DaemonStatus).await,
                    Ok(ServerResponse::Status(info)) if info.protocol_version == PROTOCOL_VERSION
                );
                if version_matches {
                    return Ok(client);
                }
                // Stale background wmuxd from an older release: gracefully persist snapshot & shut down.
                let _ = client.request(ClientRequest::ShutdownDaemon).await;
                drop(client);
                wait_for_pipe_shutdown(&pipe).await;
            }
        }

        spawn_background_daemon(&pipe)?;
        let stream = open_pipe_with_retry(&pipe, 30)
            .await
            .with_context(|| format!("failed to connect to wmuxd on {pipe} after spawn"))?;
        let client = Self::from_pipe(stream, subscribe_events);
        let _ = client
            .request(ClientRequest::Hello {
                client_kind,
                subscribe_events,
            })
            .await?;
        Ok(client)
    }

    pub async fn connect_existing(
        pipe_name: Option<String>,
        client_kind: ClientKind,
        subscribe_events: bool,
    ) -> Result<Self> {
        let pipe = pipe_name.unwrap_or_else(Self::resolve_pipe_name);
        let stream = open_pipe_with_retry(&pipe, 5)
            .await
            .with_context(|| format!("wmuxd is not running on {pipe}"))?;
        let client = Self::from_pipe(stream, subscribe_events);
        let _ = client
            .request(ClientRequest::Hello {
                client_kind,
                subscribe_events,
            })
            .await?;
        Ok(client)
    }

    fn from_pipe(pipe: NamedPipeClient, subscribe_events: bool) -> Self {
        let (mut reader, mut writer) = tokio::io::split(pipe);
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<ServerResponse>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (ev_tx, ev_rx) = if subscribe_events {
            let (tx, rx) = mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if writer.write_all(&frame).await.is_err() {
                    break;
                }
            }
        });

        let pending_reader = Arc::clone(&pending);
        tokio::spawn(async move {
            let mut decoder = FrameDecoder::new();
            let mut buf = [0u8; 8192];
            loop {
                let n = match reader.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(_) => break,
                };
                decoder.push(&buf[..n]);
                while let Ok(Some(msg)) = decoder.try_decode_server_message() {
                    match msg {
                        ServerMessage::Response {
                            request_id,
                            response,
                        } => {
                            if let Some(tx) = pending_reader.lock().await.remove(&request_id) {
                                let _ = tx.send(response);
                            }
                        }
                        ServerMessage::Event(ev) => {
                            if let Some(tx) = &ev_tx {
                                let _ = tx.send(ev);
                            }
                        }
                    }
                }
            }
            pending_reader.lock().await.clear();
        });

        Self {
            next_id: AtomicU64::new(1),
            out_tx,
            pending,
            events_rx: ev_rx,
        }
    }

    pub fn take_events_receiver(&mut self) -> Option<mpsc::UnboundedReceiver<ServerEvent>> {
        self.events_rx.take()
    }

    pub async fn request(&self, request: ClientRequest) -> Result<ServerResponse> {
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(request_id, tx);

        let envelope = ClientEnvelope {
            request_id,
            request,
        };
        let frame = encode_frame(&envelope)?;
        self.out_tx
            .send(frame)
            .map_err(|_| anyhow::anyhow!("daemon IPC connection closed"))?;

        rx.await
            .map_err(|_| anyhow::anyhow!("daemon disconnected before responding"))
    }
}

async fn wait_for_pipe_shutdown(pipe_name: &str) {
    for _ in 0..20 {
        if ClientOptions::new().open(pipe_name).is_err() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    }
}

async fn open_pipe_with_retry(pipe_name: &str, attempts: usize) -> Result<NamedPipeClient> {
    let mut last_err = None;
    for attempt in 0..attempts {
        match ClientOptions::new().open(pipe_name) {
            Ok(client) => return Ok(client),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < attempts {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    }
    Err(anyhow::anyhow!(
        "could not open pipe {pipe_name}: {:?}",
        last_err
    ))
}

fn find_daemon_executable() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        for candidate_exe in [Some(exe.clone()), std::fs::canonicalize(&exe).ok()]
            .into_iter()
            .flatten()
        {
            if let Some(dir) = candidate_exe.parent() {
                let sibling = dir.join("wmuxd.exe");
                if sibling.is_file() {
                    return Some(sibling);
                }
            }
        }
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("wmuxd.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn spawn_background_daemon(pipe_name: &str) -> Result<()> {
    let Some(daemon_exe) = find_daemon_executable() else {
        bail!("could not locate wmuxd.exe next to wmux.exe or in PATH");
    };
    let mut cmd = std::process::Command::new(&daemon_exe);
    cmd.env("WMUX_PIPE", pipe_name)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    cmd.spawn()
        .with_context(|| format!("failed to launch daemon {}", daemon_exe.display()))?;
    Ok(())
}
