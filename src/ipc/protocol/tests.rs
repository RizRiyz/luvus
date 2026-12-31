use super::*;

/// `Hello` is decoded before the version check, so its encoded shape must stay
/// byte-for-byte stable across releases. If this fails, an older client can no
/// longer reach the version-mismatch `Welcome` that tells the user to restart —
/// put the new field in a post-handshake message instead of `Hello`.
#[test]
fn hello_wire_shape_is_frozen() {
    let mut buf = Vec::new();
    write_message(
        &mut buf,
        &ClientMessage::Hello {
            version: 7,
            cols: 80,
            rows: 24,
        },
    )
    .unwrap();
    // 4-byte length prefix, then variant 0 followed by three varints.
    assert_eq!(buf, [4, 0, 0, 0, 0, 7, 80, 24], "Hello wire shape changed");
}

/// The reverse of the guarantee above: a peer that only knows the three frozen
/// fields still decodes a current `Hello`, which is what lets an older server
/// read the version and answer with a mismatch error instead of hanging up.
#[test]
fn frozen_hello_decodes_without_later_fields() {
    #[derive(Deserialize)]
    enum LegacyClientMessage {
        Hello { version: u32, cols: u16, rows: u16 },
    }

    let mut buf = Vec::new();
    write_message(
        &mut buf,
        &ClientMessage::Hello {
            version: PROTOCOL_VERSION,
            cols: 100,
            rows: 40,
        },
    )
    .unwrap();
    let LegacyClientMessage::Hello {
        version,
        cols,
        rows,
    } = read_message::<_, LegacyClientMessage>(&mut &buf[..]).unwrap();
    assert_eq!((version, cols, rows), (PROTOCOL_VERSION, 100, 40));
}

/// `Welcome` is the server half of the pre-version handshake. Both an old
/// server reply and a current mismatch reply must remain decodable before
/// either peer knows whether later messages are compatible.
#[test]
fn welcome_wire_shape_is_backward_decodable() {
    #[derive(Serialize, Deserialize)]
    enum LegacyServerMessage {
        Welcome { version: u32, error: Option<String> },
    }

    let mut old_reply = Vec::new();
    write_message(
        &mut old_reply,
        &LegacyServerMessage::Welcome {
            version: 5,
            error: Some("protocol version mismatch".into()),
        },
    )
    .unwrap();
    assert!(matches!(
        read_message::<_, ServerMessage>(&mut &old_reply[..]).unwrap(),
        ServerMessage::Welcome { version: 5, error: Some(error) }
            if error == "protocol version mismatch"
    ));

    let mut current_reply = Vec::new();
    write_message(
        &mut current_reply,
        &ServerMessage::Welcome {
            version: PROTOCOL_VERSION,
            error: Some("protocol version mismatch".into()),
        },
    )
    .unwrap();
    assert!(matches!(
        read_message::<_, LegacyServerMessage>(&mut &current_reply[..]).unwrap(),
        LegacyServerMessage::Welcome { version, error: Some(error) }
            if version == PROTOCOL_VERSION && error == "protocol version mismatch"
    ));
}

/// v0.14.1 moved `Welcome` to variant one. A current server must answer
/// that released client in the shape it can decode, while retaining the
/// frozen variant-zero shape for every other protocol generation.
#[test]
fn version_mismatch_reply_matches_the_requesting_client_wire_shape() {
    #[allow(dead_code)]
    #[derive(Deserialize)]
    enum V0141ServerMessage {
        ShellSidebars,
        Welcome { version: u32, error: Option<String> },
    }

    let mut v0141_reply = Vec::new();
    write_version_mismatch(&mut v0141_reply, Some(V0141_PROTOCOL_VERSION)).unwrap();
    assert!(matches!(
        read_message::<_, V0141ServerMessage>(&mut &v0141_reply[..]).unwrap(),
        V0141ServerMessage::Welcome { version, error: Some(error) }
            if version == PROTOCOL_VERSION && error == "protocol version mismatch"
    ));

    let mut frozen_reply = Vec::new();
    write_version_mismatch(&mut frozen_reply, Some(6)).unwrap();
    assert!(matches!(
        read_message::<_, ServerMessage>(&mut &frozen_reply[..]).unwrap(),
        ServerMessage::Welcome { version, error: Some(error) }
            if version == PROTOCOL_VERSION && error == "protocol version mismatch"
    ));
}

#[test]
fn message_roundtrip() {
    let msg = ServerMessage::Frame(FrameData {
        width: 2,
        height: 1,
        cells: vec![
            CellData {
                symbol: "x".into(),
                fg: pack(Color::Rgb(1, 2, 3)),
                bg: 0,
                mods: 0,
            },
            CellData {
                symbol: "y".into(),
                fg: pack(Color::Indexed(5)),
                bg: 0,
                mods: 0,
            },
        ],
        hyperlinks: Vec::new(),
        cursor: Some((1, 0)),
        cursor_visible: true,
        cursor_style: HostCursorStyle::default(),
        graphics: Vec::new(),
    });
    let mut buf = Vec::new();
    write_message(&mut buf, &msg).unwrap();
    let back: ServerMessage = read_message(&mut &buf[..]).unwrap();
    match back {
        ServerMessage::Frame(f) => {
            assert_eq!(f.width, 2);
            assert_eq!(f.cells[0].symbol, "x");
            assert_eq!(unpack(f.cells[0].fg), Color::Rgb(1, 2, 3));
            assert_eq!(unpack(f.cells[1].fg), Color::Indexed(5));
            assert_eq!(f.cursor, Some((1, 0)));
        }
        _ => panic!("wrong variant"),
    }
}

#[test]
fn machine_health_identity_and_overlay_roundtrip() {
    let mut bytes = Vec::new();
    write_message(&mut bytes, &ClientMessage::HealthCheck { nonce: 41 }).unwrap();
    assert!(matches!(
        read_message::<_, ClientMessage>(&mut &bytes[..]).unwrap(),
        ClientMessage::HealthCheck { nonce: 41 }
    ));

    bytes.clear();
    write_message(
        &mut bytes,
        &ServerMessage::EndpointIdentity {
            boot_id: 9,
            session: "review".into(),
        },
    )
    .unwrap();
    assert!(matches!(
        read_message::<_, ServerMessage>(&mut &bytes[..]).unwrap(),
        ServerMessage::EndpointIdentity { boot_id: 9, session } if session == "review"
    ));

    bytes.clear();
    write_message(
        &mut bytes,
        &ServerMessage::MachineCatalogChanged { revision: 12 },
    )
    .unwrap();
    assert!(matches!(
        read_message::<_, ServerMessage>(&mut &bytes[..]).unwrap(),
        ServerMessage::MachineCatalogChanged { revision: 12 }
    ));

    bytes.clear();
    let modal = ShellDockBlock {
        x: 12,
        y: 4,
        width: 76,
        height: 26,
    };
    write_message(
        &mut bytes,
        &ServerMessage::OpenMachineCreate {
            theme: MachineFormTheme {
                surface: 0,
                border: 1,
                text: 2,
                subtext0: 3,
                subtext1: 4,
                accent: 5,
                accent_text: 6,
                divider: 7,
                rule: 8,
                error: 9,
            },
            modal,
        },
    )
    .unwrap();
    assert!(matches!(
        read_message::<_, ServerMessage>(&mut &bytes[..]).unwrap(),
        ServerMessage::OpenMachineCreate { modal: decoded, .. } if decoded == modal
    ));

    bytes.clear();
    let mut shell_layout = crate::config::SidebarsConfig::default_layout();
    // The wire projection is produced by `Sidebars::to_config`, which
    // always preserves the last concrete Files side.
    shell_layout.files_side = Some(crate::app::Side::Left);
    let shell = ShellSidebars {
        revision: 4,
        layout: shell_layout,
        workspace_paths: false,
    };
    write_message(&mut bytes, &ClientMessage::ShellSidebars(shell.clone())).unwrap();
    assert!(matches!(
        read_message::<_, ClientMessage>(&mut &bytes[..]).unwrap(),
        ClientMessage::ShellSidebars(decoded) if decoded == shell
    ));

    let dock = ShellDockRect {
        resize: None,
        session_slot: Some(ShellDockBlock {
            x: 5,
            y: 0,
            width: 24,
            height: 1,
        }),
        session_button: Some(ShellDockBlock {
            x: 5,
            y: 0,
            width: 10,
            height: 1,
        }),
        overlay: Some(ShellDockBlock {
            x: 4,
            y: 3,
            width: 20,
            height: 8,
        }),
        overlay_dims_background: true,
        workspace_focused: false,
        workspace_modal: true,
        x: 0,
        y: 1,
        width: 30,
        height: 20,
        show_paths: false,
        normal_fg: 0,
        secondary_fg: 0,
        branch_fg: 0,
        active_fg: 0,
        active_secondary_fg: 0,
        active_bg: 0,
        chrome: MachineFormTheme {
            surface: 0,
            border: 0,
            text: 0,
            subtext0: 0,
            subtext1: 0,
            accent: 0,
            accent_text: 0,
            divider: 0,
            rule: 0,
            error: 0,
        },
    };
    bytes.clear();
    write_message(&mut bytes, &ServerMessage::ShellDock(Some(dock))).unwrap();
    assert!(matches!(
        read_message::<_, ServerMessage>(&mut &bytes[..]).unwrap(),
        ServerMessage::ShellDock(Some(decoded)) if decoded == dock
    ));
}

#[test]
fn sound_signal_roundtrip_preserves_style_and_cue() {
    let signal = crate::sound::SoundSignal {
        cue: crate::sound::SoundCue::Blocked,
        style: crate::sound::SoundStyle::Pulse,
    };
    let mut bytes = Vec::new();
    write_message(&mut bytes, &ServerMessage::Sound(signal)).unwrap();
    assert!(matches!(
        read_message::<_, ServerMessage>(&mut &bytes[..]).unwrap(),
        ServerMessage::Sound(decoded) if decoded == signal
    ));
}

#[test]
fn logical_session_switch_roundtrips_without_a_socket_path() {
    let mut bytes = Vec::new();
    write_message(
        &mut bytes,
        &ServerMessage::SwitchSession { name: "api".into() },
    )
    .unwrap();
    assert!(matches!(
        read_message::<_, ServerMessage>(&mut &bytes[..]).unwrap(),
        ServerMessage::SwitchSession { name } if name == "api"
    ));
}

#[test]
fn clipboard_image_roundtrips_as_binary_png_data() {
    let png =
        crate::clipboard_image::encode_rgba_png(1, 1, |_, _| [1, 2, 3, 255]).expect("fixture PNG");
    let mut bytes = Vec::new();
    write_message(&mut bytes, &ClientMessage::ClipboardImage(png.clone())).unwrap();
    assert!(matches!(
        read_message::<_, ClientMessage>(&mut &bytes[..]).unwrap(),
        ClientMessage::ClipboardImage(decoded) if decoded == png
    ));
}

#[test]
fn clipboard_image_rejects_an_oversized_declared_length_before_allocation() {
    let config = bincode::config::standard();
    let mut encoded =
        bincode::serde::encode_to_vec(ClientMessage::ClipboardImage(Vec::new()), config).unwrap();
    assert_eq!(
        encoded.pop(),
        Some(0),
        "empty image ends with a zero length"
    );
    encoded.extend(
        bincode::serde::encode_to_vec(crate::clipboard_image::MAX_PNG_BYTES + 1, config).unwrap(),
    );

    let mut frame = Vec::with_capacity(encoded.len() + 4);
    frame.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
    frame.extend_from_slice(&encoded);
    let error = match read_message::<_, ClientMessage>(&mut &frame[..]) {
        Ok(_) => panic!("oversized clipboard image length must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error
        .to_string()
        .contains("clipboard image exceeds size limit"));
}

/// A wide glyph written through ratatui's own `set_string` (the path modals,
/// the sidebar, the git tab, and every other chrome surface use) leaves its
/// second column as a space (`symbol: None`). Serialization must blank that
/// continuation so the client doesn't blit the space over the glyph's right
/// half — the emoji-shift bug, previously fixed for panes only.
#[test]
fn wire_blanks_wide_glyph_continuation_from_ratatui_chrome() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Style;
    let mut buf = Buffer::empty(Rect::new(0, 0, 6, 1));
    buf.set_string(0, 0, "🔴X", Style::default());
    // Sanity: ratatui itself leaves a *space* in the continuation column.
    assert_eq!(
        buf[(1, 0)].symbol(),
        " ",
        "ratatui leaves a space, not empty"
    );

    // Full-frame serialization blanks it.
    let frame = frame_from_buffer(&buf, None, false, HostCursorStyle::default());
    assert_eq!(frame.cells[0].symbol, "🔴", "emoji at col 0");
    assert_eq!(
        frame.cells[1].symbol, "",
        "continuation blanked (was a space)"
    );
    assert_eq!(frame.cells[2].symbol, "X", "next glyph stays at col 2");

    // The per-frame diff path blanks it too, so a modal that repaints via
    // `diff_buffer` (the hot path) is fixed as well.
    let mut prev = frame_from_buffer(
        &Buffer::empty(Rect::new(0, 0, 6, 1)),
        None,
        false,
        HostCursorStyle::default(),
    );
    let runs = diff_buffer(&mut prev, &buf);
    let changed: Vec<&str> = runs
        .iter()
        .flat_map(|r| r.symbols.iter().map(String::as_str))
        .collect();
    assert!(
        changed.contains(&"🔴") && changed.contains(&"") && !changed.contains(&" "),
        "diff sends the emoji + an empty continuation, never a space: {changed:?}"
    );
}

#[test]
fn diff_buffer_emits_changed_runs_and_updates_prev_in_place() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    let area = Rect::new(0, 0, 4, 2);
    // `prev` starts as the blank buffer.
    let mut prev = frame_from_buffer(
        &Buffer::empty(area),
        None,
        false,
        HostCursorStyle::default(),
    );
    // A buffer with two adjacent changed cells on row 0.
    let mut buf = Buffer::empty(area);
    buf[(1, 0)].set_symbol("a");
    buf[(2, 0)].set_symbol("b");

    let runs = diff_buffer(&mut prev, &buf);
    assert_eq!(runs.len(), 1, "adjacent same-style cells coalesce");
    assert_eq!(runs[0].start, 1);
    assert_eq!(runs[0].symbols, vec!["a".to_string(), "b".to_string()]);
    // `prev` was updated in place to equal the buffer.
    assert_eq!(
        prev.cells,
        frame_from_buffer(&buf, None, false, HostCursorStyle::default()).cells
    );
    // Diffing the same buffer again yields nothing (no spurious frames).
    assert!(diff_buffer(&mut prev, &buf).is_empty());
}

#[test]
fn diff_and_apply_roundtrip() {
    let cell = |s: &str| CellData {
        symbol: s.into(),
        fg: 0,
        bg: 0,
        mods: 0,
    };
    let old = FrameData {
        width: 3,
        height: 1,
        cells: vec![cell("a"), cell("b"), cell("c")],
        hyperlinks: Vec::new(),
        cursor: Some((0, 0)),
        cursor_visible: true,
        cursor_style: HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    let mut new = old.clone();
    new.cells[1] = cell("X"); // one cell changed
    new.cursor = Some((1, 0));

    let runs = diff_runs(&old, &new);
    assert_eq!(runs.len(), 1, "one run for the single changed cell");
    assert_eq!(runs[0].start, 1);
    assert_eq!(runs[0].symbols, vec!["X".to_string()]);

    // Applying the diff to `old` reconstructs `new` exactly.
    let mut rebuilt = old.clone();
    apply_diff(
        &mut rebuilt,
        &FrameDiff {
            width: new.width,
            height: new.height,
            runs,
            cursor: new.cursor,
            cursor_visible: new.cursor_visible,
            cursor_style: HostCursorStyle::default(),
            graphics: Vec::new(),
        },
    );
    assert!(rebuilt == new, "diff reconstructs the new frame");
}

#[test]
fn hyperlink_projection_preserves_mjs_target_and_can_be_removed() {
    let label = "server/scripts/reconcile.mjs";
    let cells = label
        .chars()
        .map(|character| CellData {
            symbol: character.to_string(),
            fg: 7,
            bg: 0,
            mods: 0,
        })
        .collect::<Vec<_>>();
    let frame = FrameData {
        width: cells.len() as u16,
        height: 1,
        cells,
        hyperlinks: Vec::new(),
        cursor: None,
        cursor_visible: false,
        cursor_style: HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    let links = [crate::app::RenderedHyperlink {
        pane: crate::ids::PaneId(7),
        y: 0,
        start: 0,
        end: frame.width,
        uri: "file:///repo/server/scripts/reconcile.mjs".into(),
    }];

    let projected = frame_hyperlinks(&frame, &links);
    assert_eq!(projected.len(), 1);
    assert_eq!(projected[0].uri, links[0].uri);
    assert_eq!(projected[0].start, 0);
    assert_eq!(projected[0].end, label.len() as u32);

    assert!(frame_hyperlinks(&frame, &[]).is_empty());
}

#[test]
fn hyperlink_intersection_detects_only_changed_link_cells() {
    let hyperlink = FrameHyperlink {
        start: 4,
        end: 8,
        uri: "file:///repo/server/task.mjs".into(),
    };
    let run = |start, symbols: &[&str]| DiffRun {
        start,
        fg: 7,
        bg: 0,
        mods: 0,
        symbols: symbols.iter().map(|symbol| (*symbol).into()).collect(),
    };

    assert!(!diff_intersects_hyperlinks(
        &[run(0, &["a", "b", "c", "d"])],
        std::slice::from_ref(&hyperlink)
    ));
    assert!(diff_intersects_hyperlinks(
        &[run(7, &["x"])],
        std::slice::from_ref(&hyperlink)
    ));
    assert!(!diff_intersects_hyperlinks(&[run(8, &["x"])], &[hyperlink]));
}

#[test]
fn diff_coalesces_adjacent_same_style_into_one_run() {
    let c = |s: &str, fg: u32| CellData {
        symbol: s.into(),
        fg,
        bg: 0,
        mods: 0,
    };
    let old = FrameData {
        width: 5,
        height: 1,
        cells: vec![c(" ", 0), c(" ", 0), c(" ", 0), c(" ", 0), c(" ", 0)],
        hyperlinks: Vec::new(),
        cursor: None,
        cursor_visible: false,
        cursor_style: HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    let mut new = old.clone();
    // "hi" same color at 1..3, then a different-color "X" at 3.
    new.cells[1] = c("h", 7);
    new.cells[2] = c("i", 7);
    new.cells[3] = c("X", 9);
    let runs = diff_runs(&old, &new);
    assert_eq!(
        runs.len(),
        2,
        "same-style cells coalesce; a new style breaks"
    );
    assert_eq!(runs[0].start, 1);
    assert_eq!(runs[0].symbols, vec!["h".to_string(), "i".to_string()]);
    assert_eq!(runs[1].symbols, vec!["X".to_string()]);
}

#[test]
fn client_reconstructs_a_frame_then_diff_stream_over_the_wire() {
    // Models exactly what a client receives: a full Frame, then a FrameDiff —
    // both serialized + deserialized, then applied like the client does.
    let cell = |s: &str, fg: u32| CellData {
        symbol: s.into(),
        fg,
        bg: 0,
        mods: 0,
    };
    let f1 = FrameData {
        width: 2,
        height: 2,
        cells: vec![cell("a", 1), cell("b", 2), cell("c", 3), cell("d", 4)],
        hyperlinks: Vec::new(),
        cursor: Some((0, 0)),
        cursor_visible: true,
        cursor_style: HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    let mut f2 = f1.clone();
    f2.cells[3] = cell("Z", 9);
    f2.cursor = Some((1, 1));

    // Server side: full frame, then a diff.
    let frame_msg = ServerMessage::Frame(f1.clone());
    let diff_msg = ServerMessage::FrameDiff(FrameDiff {
        width: f2.width,
        height: f2.height,
        runs: diff_runs(&f1, &f2),
        cursor: f2.cursor,
        cursor_visible: f2.cursor_visible,
        cursor_style: HostCursorStyle::default(),
        graphics: Vec::new(),
    });
    let mut wire = Vec::new();
    write_message(&mut wire, &frame_msg).unwrap();
    write_message(&mut wire, &diff_msg).unwrap();

    // Client side: read both, reconstruct.
    let mut r = &wire[..];
    let mut current = match read_message::<_, ServerMessage>(&mut r).unwrap() {
        ServerMessage::Frame(f) => f,
        _ => panic!("first message must be a full Frame"),
    };
    if let ServerMessage::FrameDiff(d) = read_message::<_, ServerMessage>(&mut r).unwrap() {
        apply_diff(&mut current, &d);
    } else {
        panic!("expected a FrameDiff");
    }
    assert!(current == f2, "client reconstructs f2 from Frame + Diff");
}

#[test]
fn downsample_to_256() {
    // near-black → a dark index (grayscale or cube corner), always Indexed.
    match to_256(Color::Rgb(0x11, 0x11, 0x16)) {
        Color::Indexed(i) => assert!(!(16..232).contains(&i), "got {i}"),
        other => panic!("expected indexed, got {other:?}"),
    }
    assert!(matches!(
        to_256(Color::Rgb(0xe2, 0xb0, 0x6a)),
        Color::Indexed(_)
    ));
    // Already-indexed and reset pass through unchanged.
    assert_eq!(to_256(Color::Indexed(5)), Color::Indexed(5));
    assert_eq!(to_256(Color::Reset), Color::Reset);
}
