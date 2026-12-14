use wmux_protocol::ipc::{
    ClientRequest, CodecError, DEFAULT_MAX_FRAME_SIZE, FrameDecoder, ServerEvent, ServerMessage,
    ServerResponse, encode_frame, encode_server_message, fit_block_upserted_event_to_budget,
    fit_pane_blocks_response_to_budget,
};
use wmux_protocol::layout::{SplitAxis, SplitTree};
use wmux_protocol::model::{
    AgentStatus, BlockId, BlockLine, BlockSpan, BlockState, CellFlags, CommandBlock,
    CommandBlockSummary, CursorSnapshot, DirtyRow, PaneId, ProcessTelemetry, Rgb, ShellProfile,
    TabId, TerminalCell, TerminalScreen, TerminalScreenDelta, WorkspaceId,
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
        alt_screen: true,
        active_start_row: Some(12),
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
        alt_screen: false,
        active_start_row: None,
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
        alt_screen: false,
        active_start_row: Some(1),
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
        alt_screen: true,
        active_start_row: None,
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
    assert!(screen.alt_screen);
    assert_eq!(screen.active_start_row, None);
}

#[test]
fn block_models_and_v6_ipc_round_trip() {
    let pane_id = PaneId::new();
    let default_bg = Rgb::new(15, 18, 25);
    let mut row = blank_row(12);
    row[0].ch = 'O';
    row[0].flags.bold = true;
    row[1].ch = 'K';
    row[1].flags.bold = true;
    row[2].ch = '!';
    let line = BlockLine::from_cells(&row, default_bg);
    assert_eq!(line.plain_text(), "OK!");
    assert_eq!(line.spans.len(), 2);

    let block = CommandBlock {
        summary: CommandBlockSummary {
            id: BlockId(3),
            pane_id,
            command: "npm run dev".to_string(),
            cwd: Some("E:\\repo".to_string()),
            git_branch: Some("main".to_string()),
            state: BlockState::Running,
            started_at_ms: 1_700_000_000_000,
            finished_at_ms: None,
            total_lines: 1,
            truncated_head_lines: 0,
            alt_screen_used: false,
            process: Some(ProcessTelemetry {
                pid: 4242,
                name: "node.exe".to_string(),
                memory_bytes: 128 * 1024 * 1024,
                listening_ports: vec![3000, 5173],
                child_count: 2,
            }),
        },
        lines: vec![line],
    };
    assert_eq!(block.plain_output(), "OK!");

    let events = vec![
        ServerMessage::Event(ServerEvent::BlockUpserted {
            pane_id,
            block: block.clone(),
        }),
        ServerMessage::Event(ServerEvent::ProcessTelemetryUpdated {
            pane_id,
            block_id: BlockId(3),
            telemetry: block.summary.process.clone(),
        }),
        ServerMessage::Event(ServerEvent::BlockDeleted {
            pane_id,
            block_id: BlockId(3),
        }),
        ServerMessage::Response {
            request_id: 99,
            response: ServerResponse::PaneBlocks {
                pane_id,
                blocks: vec![block.clone()],
                active_block: Some(block.summary.clone()),
            },
        },
    ];

    let mut decoder = FrameDecoder::new();
    for ev in &events {
        decoder.push(&encode_server_message(ev).unwrap());
    }
    let mut decoded = Vec::new();
    while let Some(m) = decoder.try_decode_server_message().unwrap() {
        decoded.push(m);
    }
    assert_eq!(decoded, events);

    let reqs = vec![
        ClientRequest::GetPaneBlocks { pane_id },
        ClientRequest::DeleteBlock {
            pane_id,
            block_id: BlockId(3),
        },
        ClientRequest::StopPaneProcess {
            pane_id,
            force: true,
        },
        ClientRequest::RestartPaneBlock {
            pane_id,
            block_id: Some(BlockId(3)),
        },
    ];
    for req in &reqs {
        let wire = encode_frame(req).unwrap();
        decoder.push(&wire);
        let parsed: ClientRequest = decoder.try_decode().unwrap().unwrap();
        assert_eq!(&parsed, req);
    }
}

fn make_colorful_block(
    pane_id: PaneId,
    block_id: u64,
    line_count: usize,
    spans_per_line: usize,
) -> CommandBlock {
    let lines = (0..line_count)
        .map(|line_idx| {
            let spans = (0..spans_per_line)
                .map(|col| BlockSpan {
                    text: format!("L{line_idx:04}C{col:03}"),
                    fg: Rgb::new((col % 251) as u8, ((line_idx * 7) % 251) as u8, 200),
                    bg: Rgb::new(15, 18, 25),
                    flags: CellFlags {
                        bold: col % 2 == 0,
                        ..CellFlags::default()
                    },
                })
                .collect();
            BlockLine { spans }
        })
        .collect();
    CommandBlock {
        summary: CommandBlockSummary {
            id: BlockId(block_id),
            pane_id,
            command: format!("cmd-{block_id}"),
            cwd: Some("E:\\repo".to_string()),
            git_branch: Some("main".to_string()),
            state: BlockState::Completed { exit_code: Some(0) },
            started_at_ms: 1_700_000_000_000 + block_id,
            finished_at_ms: Some(1_700_000_000_500 + block_id),
            total_lines: line_count,
            truncated_head_lines: 0,
            alt_screen_used: false,
            process: None,
        },
        lines,
    }
}

#[test]
fn pane_blocks_budget_guard_drops_oldest_blocks_and_trims_single_huge_block() {
    let pane_id = PaneId::new();
    let b1 = make_colorful_block(pane_id, 1, 6, 4);
    let b2 = make_colorful_block(pane_id, 2, 6, 4);
    let b3 = make_colorful_block(pane_id, 3, 6, 4);

    // 1. Generous budget keeps all blocks untouched.
    let full_resp = fit_pane_blocks_response_to_budget(
        pane_id,
        vec![b1.clone(), b2.clone(), b3.clone()],
        None,
        DEFAULT_MAX_FRAME_SIZE,
    );
    match full_resp {
        ServerResponse::PaneBlocks { blocks, .. } => {
            assert_eq!(blocks.len(), 3);
            assert_eq!(blocks[0].summary.id, BlockId(1));
            assert_eq!(blocks[2].summary.id, BlockId(3));
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 2. Tight budget fits ~2 blocks -> drops oldest block (b1), keeps chronological [b2, b3].
    let two_blocks_size = encode_server_message(&ServerMessage::Response {
        request_id: u64::MAX,
        response: ServerResponse::PaneBlocks {
            pane_id,
            blocks: vec![b2.clone(), b3.clone()],
            active_block: None,
        },
    })
    .unwrap()
    .len()
        - 4;
    let trimmed_multi = fit_pane_blocks_response_to_budget(
        pane_id,
        vec![b1.clone(), b2.clone(), b3.clone()],
        None,
        two_blocks_size,
    );
    match &trimmed_multi {
        ServerResponse::PaneBlocks { blocks, .. } => {
            assert_eq!(blocks.len(), 2);
            assert_eq!(blocks[0].summary.id, BlockId(2));
            assert_eq!(blocks[1].summary.id, BlockId(3));
        }
        other => panic!("unexpected: {other:?}"),
    }
    let wire = encode_server_message(&ServerMessage::Response {
        request_id: 77,
        response: trimmed_multi,
    })
    .unwrap();
    assert!(wire.len() - 4 <= two_blocks_size);

    // 3. Single oversized block trims oldest lines while preserving newest lines & truncated count.
    let huge_single = make_colorful_block(pane_id, 9, 40, 6);
    let single_budget = 6_000;
    let trimmed_single = fit_pane_blocks_response_to_budget(
        pane_id,
        vec![huge_single.clone()],
        None,
        single_budget,
    );
    match &trimmed_single {
        ServerResponse::PaneBlocks { blocks, .. } => {
            assert_eq!(blocks.len(), 1);
            let b = &blocks[0];
            assert!(!b.lines.is_empty());
            assert!(b.lines.len() < 40);
            assert_eq!(b.summary.truncated_head_lines, 40 - b.lines.len());
            assert!(
                b.lines.last().unwrap().plain_text().contains("L0039"),
                "newest line must be preserved when trimming oldest lines"
            );
        }
        other => panic!("unexpected: {other:?}"),
    }
    let single_wire = encode_server_message(&ServerMessage::Response {
        request_id: 88,
        response: trimmed_single.clone(),
    })
    .unwrap();
    assert!(single_wire.len() - 4 <= single_budget);

    let mut decoder = FrameDecoder::with_max_frame_size(single_budget);
    decoder.push(&single_wire);
    let decoded = decoder.try_decode_server_message().unwrap().unwrap();
    assert_eq!(
        decoded,
        ServerMessage::Response {
            request_id: 88,
            response: trimmed_single,
        }
    );

    // 4. BlockUpserted event guard also trims single oversized block within budget.
    let upserted = fit_block_upserted_event_to_budget(pane_id, huge_single, single_budget);
    let ev_wire = encode_server_message(&ServerMessage::Event(upserted.clone())).unwrap();
    assert!(ev_wire.len() - 4 <= single_budget);
    match upserted {
        ServerEvent::BlockUpserted { block, .. } => {
            assert!(block.lines.len() < 40);
            assert_eq!(block.summary.truncated_head_lines, 40 - block.lines.len());
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn pane_blocks_budget_guard_prevents_default_16mib_frame_too_large() {
    let pane_id = PaneId::new();
    // 600 wide colorful lines (~200 spans/line) easily exceeds DEFAULT_MAX_FRAME_SIZE (16 MiB).
    let huge_blocks: Vec<CommandBlock> = (1..=4)
        .map(|i| make_colorful_block(pane_id, i, 150, 200))
        .collect();

    let raw_msg = ServerMessage::Response {
        request_id: 1,
        response: ServerResponse::PaneBlocks {
            pane_id,
            blocks: huge_blocks.clone(),
            active_block: None,
        },
    };
    assert!(
        matches!(encode_server_message(&raw_msg), Err(CodecError::FrameTooLarge { .. })),
        "untrimmed colorful payload must exceed 16 MiB to validate the guard"
    );

    let guarded = fit_pane_blocks_response_to_budget(
        pane_id,
        huge_blocks,
        None,
        DEFAULT_MAX_FRAME_SIZE,
    );
    let guarded_msg = ServerMessage::Response {
        request_id: 1,
        response: guarded,
    };
    let wire = encode_server_message(&guarded_msg).unwrap();
    assert!(wire.len() - 4 <= DEFAULT_MAX_FRAME_SIZE);

    let mut decoder = FrameDecoder::new();
    decoder.push(&wire);
    let decoded = decoder.try_decode_server_message().unwrap().unwrap();
    assert_eq!(decoded, guarded_msg);
}
