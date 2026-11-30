use wmux_protocol::ipc::{
    ClientRequest, CodecError, FrameDecoder, ServerMessage, ServerResponse, encode_frame,
};
use wmux_protocol::layout::{SplitAxis, SplitTree};
use wmux_protocol::model::{AgentStatus, PaneId, ShellProfile, TabId, WorkspaceId};
use wmux_protocol::snapshot::{
    PaneSnapshot, SNAPSHOT_SCHEMA_VERSION, SnapshotError, TabSnapshot, TopTabSnapshot,
    WorkspaceRecordSnapshot, WorkspaceSnapshot,
};

#[test]
fn frame_codec_round_trips_sticky_and_chunked_messages() {
    let p1 = PaneId::new();
    let req1 = ClientRequest::SendInput {
        pane_id: p1,
        data: b"echo hello\r\n".to_vec(),
    };
    let req2 = ClientRequest::SetAgentStatus {
        pane_id: p1,
        status: AgentStatus::WaitingInput,
        message: Some("Approve tool call?".to_string()),
    };

    let mut wire = encode_frame(&req1).unwrap();
    wire.extend_from_slice(&encode_frame(&req2).unwrap());

    let mut decoder = FrameDecoder::new();
    let mut decoded = Vec::new();
    for chunk in wire.chunks(3) {
        decoder.push(chunk);
        while let Some(msg) = decoder.try_decode::<ClientRequest>().unwrap() {
            decoded.push(msg);
        }
    }

    assert_eq!(decoded, vec![req1, req2]);
}

#[test]
fn frame_decoder_rejects_oversized_frame_without_unbounded_allocation() {
    let mut decoder = FrameDecoder::with_max_frame_size(64);
    let huge_len = (1024u32).to_be_bytes();
    decoder.push(&huge_len);
    let err = decoder.try_decode::<ServerMessage>().unwrap_err();
    assert!(matches!(err, CodecError::FrameTooLarge { size: 1024, max: 64 }));
}

#[test]
fn server_message_preserves_request_id_correlation() {
    let msg = ServerMessage::Response {
        request_id: 42,
        response: ServerResponse::Ack,
    };
    let wire = encode_frame(&msg).unwrap();
    let mut decoder = FrameDecoder::new();
    decoder.push(&wire);
    let out: ServerMessage = decoder.try_decode().unwrap().unwrap();
    assert_eq!(out, msg);

    let shells_msg = ServerMessage::Response {
        request_id: 43,
        response: ServerResponse::ShellProfiles {
            profiles: vec![ShellProfile::default_windows()],
        },
    };
    let shells_wire = encode_frame(&shells_msg).unwrap();
    decoder.push(&shells_wire);
    let shells_out: ServerMessage = decoder.try_decode().unwrap().unwrap();
    assert_eq!(shells_out, shells_msg);
}

#[test]
fn snapshot_round_trips_and_rejects_incompatible_schema_version() {
    let ws_id = WorkspaceId::new();
    let tab_id = TabId::new();
    let p1 = PaneId::new();
    let p2 = PaneId::new();
    let mut layout = SplitTree::single(p1);
    layout.split(p1, SplitAxis::Horizontal, p2).unwrap();

    let top_tab_id = TabId::new();
    let snapshot = WorkspaceSnapshot {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        active_top_tab: Some(top_tab_id),
        top_tabs: vec![TopTabSnapshot {
            id: top_tab_id,
            title: "main".to_string(),
            active_workspace: Some(ws_id),
            workspace_ids: vec![ws_id],
        }],
        active_workspace: Some(ws_id),
        workspaces: vec![WorkspaceRecordSnapshot {
            id: ws_id,
            name: "backend-api".to_string(),
            active_tab: tab_id,
            tabs: vec![TabSnapshot {
                id: tab_id,
                title: "main".to_string(),
                active_pane: p2,
                layout,
                panes: vec![
                    PaneSnapshot {
                        id: p1,
                        title: "PowerShell".to_string(),
                        cwd: Some("E:\\repo".to_string()),
                        shell: ShellProfile::default_windows(),
                    },
                    PaneSnapshot {
                        id: p2,
                        title: "Claude".to_string(),
                        cwd: Some("E:\\repo".to_string()),
                        shell: ShellProfile::default_windows(),
                    },
                ],
            }],
        }],
    };

    let json = snapshot.to_json_pretty().unwrap();
    let restored = WorkspaceSnapshot::from_json(&json).unwrap();
    assert_eq!(restored, snapshot);

    let future = json.replace(
        &format!("\"schema_version\": {}", SNAPSHOT_SCHEMA_VERSION),
        "\"schema_version\": 999",
    );
    let err = WorkspaceSnapshot::from_json(&future).unwrap_err();
    assert!(matches!(err, SnapshotError::UnsupportedVersion(999)));
}
