use crate::state::{ClientId, DaemonService};
use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use wmux_protocol::ipc::{
    ClientEnvelope, ClientKind, ClientRequest, FrameDecoder, ServerMessage, encode_server_message,
};

/// Starts the multi-client Windows Named Pipe IPC server for `wmuxd`.
/// Fails immediately if another daemon instance already owns `pipe_name`.
pub fn spawn_pipe_server(pipe_name: String, service: DaemonService) -> Result<JoinHandle<()>> {
    let first_instance = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_name)
        .with_context(|| format!("failed to bind named pipe {pipe_name}"))?;

    let shutdown = service.shutdown_signal();

    let handle = tokio::spawn(async move {
        let mut current_server = first_instance;
        loop {
            tokio::select! {
                _ = shutdown.notified() => {
                    break;
                }
                res = current_server.connect() => {
                    if let Err(err) = res {
                        tracing::error!("named pipe connect failed: {err}");
                        break;
                    }
                    let connected = current_server;
                    match ServerOptions::new().create(&pipe_name) {
                        Ok(next) => current_server = next,
                        Err(err) => {
                            tracing::error!("failed to create next pipe instance: {err}");
                            let svc = service.clone();
                            tokio::spawn(async move {
                                handle_client_connection(connected, svc).await;
                            });
                            break;
                        }
                    }
                    let svc = service.clone();
                    tokio::spawn(async move {
                        handle_client_connection(connected, svc).await;
                    });
                }
            }
        }
    });

    Ok(handle)
}

async fn handle_client_connection(pipe: NamedPipeServer, service: DaemonService) {
    let (mut reader, mut writer) = tokio::io::split(pipe);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();

    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if writer.write_all(&frame).await.is_err() {
                break;
            }
        }
    });

    let (mut client_id, _) = service.register_client(ClientKind::Cli, false).await;
    let mut event_forward_task: Option<JoinHandle<()>> = None;

    let mut decoder = FrameDecoder::new();
    let mut buf = [0u8; 8192];

    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        decoder.push(&buf[..n]);
        loop {
            let envelope = match decoder.try_decode::<ClientEnvelope>() {
                Ok(Some(env)) => env,
                Ok(None) => break,
                Err(err) => {
                    tracing::warn!("invalid IPC frame from client {}: {err}", client_id.0);
                    break;
                }
            };

            if let ClientRequest::Hello {
                client_kind,
                subscribe_events: true,
            } = &envelope.request
            {
                let old_id = client_id;
                service.unregister_client(old_id).await;
                let (new_id, ev_rx) = service.register_client(*client_kind, true).await;
                client_id = new_id;
                if let Some(mut rx) = ev_rx {
                    let tx_clone = out_tx.clone();
                    if let Some(prev) = event_forward_task.take() {
                        prev.abort();
                    }
                    event_forward_task = Some(tokio::spawn(async move {
                        while let Some(ev) = rx.recv().await {
                            match encode_server_message(&ServerMessage::Event(ev)) {
                                Ok(frame) => {
                                    if tx_clone.send(frame).is_err() {
                                        break;
                                    }
                                }
                                Err(err) => {
                                    tracing::error!("failed to encode server event: {err}");
                                }
                            }
                        }
                    }));
                }
            }

            let response = service.handle_request(client_id, envelope.request).await;
            let msg = ServerMessage::Response {
                request_id: envelope.request_id,
                response,
            };
            let frame = match encode_server_message(&msg) {
                Ok(f) => f,
                Err(err) => {
                    tracing::error!(
                        "failed to encode server response for req #{}: {err}",
                        envelope.request_id
                    );
                    let fallback = ServerMessage::Response {
                        request_id: envelope.request_id,
                        response: wmux_protocol::ipc::ServerResponse::Error {
                            code: "encode_error".to_string(),
                            message: err.to_string(),
                        },
                    };
                    match encode_server_message(&fallback) {
                        Ok(f) => f,
                        Err(_) => break,
                    }
                }
            };
            if out_tx.send(frame).is_err() {
                break;
            }
        }
    }

    if let Some(task) = event_forward_task {
        task.abort();
    }
    drop(out_tx);
    let _ = writer_task.await;
    cleanup_client(&service, client_id).await;
}

async fn cleanup_client(service: &DaemonService, client_id: ClientId) {
    service.unregister_client(client_id).await;
}
