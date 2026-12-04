use wmux_protocol::ipc::{
    ClientRequest, CodecError, FrameDecoder, ServerEvent, ServerMessage, ServerResponse,
    encode_frame, encode_server_message,
};
use wmux_protocol::layout::{SplitAxis, SplitTree};
use wmux_protocol::model::{
    AgentStatus, CellFlags, CursorSnapshot, DirtyRow, PaneId, Rgb, ShellProfile, TabId,
    TerminalCell, TerminalScreen, TerminalScreenDelta, WorkspaceId,
};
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

fn blank_row(cols: usize) -> Vec<TerminalCell> {
    vec![
        TerminalCell {
            ch: ' ',
            fg: Rgb::new(226, 232, 240),
            bg: Rgb::new(15, 18, 25),
            flags: CellFlags::default(),
        };
        cols
    ]
}

#[test]
fn binary_screen_delta_codec_round_trips_chunked_and_compresses_runs() {
    let pane_id = PaneId::new();
    let mut row0 = blank_row(120);
    for (idx, ch) in "PS E:\\repo> cargo test".chars().enumerate() {
        row0[idx].ch = ch;
        row0[idx].flags.bold = idx < 2;
    }

    let delta = TerminalScreenDelta {
        pane_id,
        seq: 7,
        full: false,
        cols: 120,
        rows: 36,
        display_offset: 0,
        history_size: 420,
        cursor: CursorSnapshot {
            col: 22,
            row: 0,
            visible: true,
        },
        title: "pwsh".to_string(),
        bracketed_paste: true,
        dirty_rows: vec![DirtyRow {
            row: 0,
            cells: row0,
        }],
    };

    let msg = ServerMessage::Event(ServerEvent::ScreenDelta(delta));
    let wire = encode_server_message(&msg).unwrap();
    // 120 cells with trailing spaces should compress under 200 bytes total!
    assert!(
        wire.len() < 200,
        "expected compact binary delta < 200 bytes, got {}",
        wire.len()
    );

    let mut wire_stream = wire.clone();
    let pong = ServerMessage::Response {
        request_id: 9,
        response: ServerResponse::Pong,
    };
    wire_stream.extend_from_slice(&encode_server_message(&pong).unwrap());

    let mut decoder = FrameDecoder::new();
    let mut out = Vec::new();
    for chunk in wire_stream.chunks(5) {
        decoder.push(chunk);
        while let Some(decoded) = decoder.try_decode_server_message().unwrap() {
            out.push(decoded);
        }
    }
    assert_eq!(out, vec![msg, pong]);

    // Truncated binary payload inside frame must return CodecError::InvalidBinaryFrame without panicking.
    let bad_payload = &[0x01u8, 0xAA, 0xBB];
    let mut bad_frame = (bad_payload.len() as u32).to_be_bytes().to_vec();
    bad_frame.extend_from_slice(bad_payload);
    decoder.push(&bad_frame);
    assert!(matches!(
        decoder.try_decode_server_message(),
        Err(CodecError::InvalidBinaryFrame(_))
    ));

    // Maliciously large dimensions (RLE bomb) must be rejected upfront before allocation.
    let mut bomb = vec![0x01u8];
    bomb.extend_from_slice(pane_id.0.as_bytes());
    bomb.extend_from_slice(&1u64.to_le_bytes()); // seq
    bomb.push(0); // flags
    bomb.extend_from_slice(&65535u16.to_le_bytes()); // cols > MAX_GRID_COLS
    bomb.extend_from_slice(&65535u16.to_le_bytes()); // rows > MAX_GRID_ROWS
    bomb.extend_from_slice(&[0u8; 20]);
    let mut bomb_frame = (bomb.len() as u32).to_be_bytes().to_vec();
    bomb_frame.extend_from_slice(&bomb);
    decoder.push(&bomb_frame);
    assert!(matches!(
        decoder.try_decode_server_message(),
        Err(CodecError::InvalidBinaryFrame(_))
    ));
}

#[test]
fn terminal_screen_apply_delta_updates_rows_and_detects_sequence_gaps() {
    let pane_id = PaneId::new();
    let mut screen = TerminalScreen {
        pane_id,
        seq: 1,
        cols: 10,
        rows: 3,
        display_offset: 0,
        history_size: 0,
        cursor: CursorSnapshot {
            col: 0,
            row: 0,
            visible: true,
        },
        rows_data: vec![blank_row(10), blank_row(10), blank_row(10)],
        title: "init".to_string(),
        bracketed_paste: false,
    };

    let mut modified_row1 = blank_row(10);
    modified_row1[0].ch = 'O';
    modified_row1[1].ch = 'K';

    let valid_delta = TerminalScreenDelta {
        pane_id,
        seq: 2,
        full: false,
        cols: 10,
        rows: 3,
        display_offset: 0,
        history_size: 5,
        cursor: CursorSnapshot {
            col: 2,
            row: 1,
            visible: true,
        },
        title: "run".to_string(),
        bracketed_paste: true,
        dirty_rows: vec![DirtyRow {
            row: 1,
            cells: modified_row1.clone(),
        }],
    };
    assert!(screen.apply_delta(&valid_delta));
    assert_eq!(screen.seq, 2);
    // Re-applying same seq=2 (e.g. concurrent Screen response + ScreenDelta event) is idempotent.
    assert!(screen.apply_delta(&valid_delta));
    assert_eq!(screen.rows_data[1][0].ch, 'O');
    assert_eq!(screen.rows_data[1][1].ch, 'K');
    assert_eq!(screen.cursor.row, 1);
    assert!(screen.bracketed_paste);

    // Sequence gap (2 -> 4) on partial delta must be rejected so caller resyncs full screen.
    let mut gapped = valid_delta.clone();
    gapped.seq = 4;
    assert!(!screen.apply_delta(&gapped));
    assert_eq!(screen.seq, 2);

    // Full delta at any sequence resets screen cleanly.
    let full_delta = TerminalScreenDelta {
        pane_id,
        seq: 10,
        full: true,
        cols: 10,
        rows: 2,
        display_offset: 0,
        history_size: 12,
        cursor: CursorSnapshot {
            col: 0,
            row: 0,
            visible: true,
        },
        title: "resized".to_string(),
        bracketed_paste: false,
        dirty_rows: vec![
            DirtyRow {
                row: 0,
                cells: modified_row1,
            },
            DirtyRow {
                row: 1,
                cells: blank_row(10),
            },
        ],
    };
    assert!(screen.apply_delta(&full_delta));
    assert_eq!(screen.seq, 10);
    assert_eq!(screen.rows, 2);
    assert_eq!(screen.rows_data.len(), 2);
}
