use super::*;

fn filter_bytes(bytes: &[u8]) -> Vec<Event> {
    let mut filter = ColorReplyFilter::default();
    let mut output = Vec::new();
    for event in super::super::decode_pending_input(bytes) {
        filter
            .push(event, Instant::now())
            .for_each(|event| output.push(event));
    }
    filter.expire().for_each(|event| output.push(event));
    output
}

fn key_text(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Key(key) => match key.code {
                KeyCode::Char(ch) => Some(ch),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn has_ctrl_g(events: &[Event]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            Event::Key(key)
                if key.code == KeyCode::Char('g')
                    && key.modifiers.contains(KeyModifiers::CONTROL)
        )
    })
}

fn assert_no_palette_text(events: &[Event]) {
    let text = key_text(events);
    assert!(!text.contains("rgb:"), "{text:?} from {events:?}");
    assert!(!text.contains("4;1"), "{text:?}");
    assert!(!has_ctrl_g(events), "BEL leaked as Ctrl-G: {events:?}");
}

/// A lone Alt+] is a key after 40ms. A reply whose prefix has matched keeps
/// its body even when the events are split by a longer gap.
#[test]
fn bare_alt_bracket_is_released_but_split_color_replies_are_not() {
    let mut filter = ColorReplyFilter::default();
    let mut output = Vec::new();
    let now = Instant::now();
    for event in super::super::decode_pending_input(b"\x1b]") {
        filter.push(event, now).for_each(|event| output.push(event));
    }
    filter
        .expire_deadline(now + PREFIX_TIMEOUT + Duration::from_millis(1))
        .for_each(|event| output.push(event));
    assert_eq!(output, super::super::decode_pending_input(b"\x1b]"));

    for reply in [
        b"\x1b]4;1;rgb:cccc/2424/1d1d\x07".as_slice(),
        b"\x1b]10;rgb:cccc/2424/1d1d\x07".as_slice(),
        b"\x1b]11;rgb:b1b1/6262/8686\x1b\\".as_slice(),
    ] {
        let events = super::super::decode_pending_input(reply);
        let mut filter = ColorReplyFilter::default();
        let mut output = Vec::new();
        let mut now = Instant::now();
        for event in events {
            filter.push(event, now).for_each(|event| output.push(event));
            now += if matches!(filter.state, ReplyState::Reply { .. }) {
                Duration::from_millis(80)
            } else {
                Duration::from_millis(5)
            };
        }
        filter.expire().for_each(|event| output.push(event));
        assert_no_palette_text(&output);
    }

    let mut filter = ColorReplyFilter::default();
    let mut output = Vec::new();
    let now = Instant::now();
    for event in super::super::decode_pending_input(b"\x1b") {
        filter.push(event, now).for_each(|event| output.push(event));
    }
    filter
        .expire_deadline(now + PREFIX_TIMEOUT + Duration::from_millis(1))
        .for_each(|event| output.push(event));
    assert_eq!(output, super::super::decode_pending_input(b"\x1b"));

    let mut filter = ColorReplyFilter::default();
    let mut output = Vec::new();
    let now = Instant::now();
    let alt_bracket = Event::Key(ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char(']'),
        KeyModifiers::ALT,
    ));
    let ex = Event::Key(KeyCode::Char('x').into());
    filter
        .push(alt_bracket.clone(), now)
        .for_each(|event| output.push(event));
    filter
        .push(ex.clone(), now)
        .for_each(|event| output.push(event));
    assert_eq!(output, vec![alt_bracket, ex]);

    let mut filter = ColorReplyFilter::default();
    let mut output = Vec::new();
    let now = Instant::now();
    for event in super::super::decode_pending_input(b"\x1b]4;1;rgb:cccc/2424/1d1d") {
        filter.push(event, now).for_each(|event| output.push(event));
    }
    assert!(matches!(filter.state, ReplyState::Reply { .. }));
    for event in super::super::decode_pending_input(b"\x07") {
        filter.push(event, now).for_each(|event| output.push(event));
    }
    assert!(
        !has_ctrl_g(&output),
        "Ctrl-G inside a reply must end it: {output:?}"
    );
    assert!(matches!(filter.state, ReplyState::Input));
}

#[test]
fn adjacent_palette_replies_do_not_leak_into_keys() {
    let bytes = b"\x1b]4;12;rgb:0707/6666/7878\x1b\\\x1b]4;6;rgb:6868/9d9d/6a6a\x07";
    let assert_clean = |events: &[Event]| {
        let text = key_text(events);
        assert!(!text.contains("rgb:"), "{text:?} from {events:?}");
        assert!(!text.contains("4;12"), "{text:?}");
        assert!(!text.contains("4;6"), "{text:?}");
    };
    assert_clean(&filter_bytes(bytes));
    let mut filter = ColorReplyFilter::default();
    let now = Instant::now();
    for event in super::super::decode_pending_input(bytes) {
        filter.push(event, now).for_each(|_| {});
    }
    assert_eq!(filter.colors.palette[12], [0x07, 0x66, 0x78]);
    assert_eq!(filter.colors.palette[6], [0x68, 0x9d, 0x6a]);
    assert_eq!(filter.colors.mask, (1 << 12) | (1 << 6));

    let events = super::super::decode_pending_input(bytes);
    for width in 1..=events.len() {
        let mut filter = ColorReplyFilter::default();
        let mut output = Vec::new();
        let now = Instant::now();
        for chunk in events.chunks(width) {
            for event in chunk {
                filter
                    .push(event.clone(), now)
                    .for_each(|event| output.push(event));
            }
        }
        filter.expire().for_each(|event| output.push(event));
        assert_clean(&output);
    }

    let mut filter = ColorReplyFilter::default();
    let mut output = Vec::new();
    let mut now = Instant::now();
    for event in &events {
        filter
            .push(event.clone(), now)
            .for_each(|event| output.push(event));
        now += Duration::from_millis(5);
    }
    filter.expire().for_each(|event| output.push(event));
    assert_clean(&output);
    assert_eq!(filter.colors.palette[12], [0x07, 0x66, 0x78]);
    assert_eq!(filter.colors.palette[6], [0x68, 0x9d, 0x6a]);

    let mut filter = ColorReplyFilter::default();
    let mut output = Vec::new();
    let now = Instant::now();
    let alt_bracket = Event::Key(ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char(']'),
        KeyModifiers::ALT,
    ));
    let ex = Event::Key(KeyCode::Char('x').into());
    filter
        .push(alt_bracket.clone(), now)
        .for_each(|event| output.push(event));
    filter
        .push(ex.clone(), now + PREFIX_TIMEOUT)
        .for_each(|event| output.push(event));
    assert_eq!(
        output,
        vec![alt_bracket, ex],
        "Alt+] followed by a normal key must not be eaten"
    );

    assert_eq!(
        filter_bytes(b"az"),
        super::super::decode_pending_input(b"az"),
        "ordinary keys must survive the palette filter"
    );

    for split in 0..=bytes.len() {
        let mut filter = ColorReplyFilter::default();
        let mut output = Vec::new();
        let now = Instant::now();
        for part in [&bytes[..split], &bytes[split..]] {
            for event in super::super::decode_pending_input(part) {
                filter.push(event, now).for_each(|event| output.push(event));
            }
        }
        filter.expire().for_each(|event| output.push(event));
        assert!(
            output.is_empty(),
            "split {split} leaked {}",
            key_text(&output)
        );
    }
}

#[test]
fn strips_only_requested_color_replies() {
    assert_eq!(
        filter_bytes(b"a\x1b]10;rgb:3c3c/3838/3636\x1b\\\x1b]11;rgb:fb/f1/c7\x07\x1b]4;1;rgb:cc/24/1d\x1b\\z"),
        super::super::decode_pending_input(b"az")
    );
    assert_eq!(
        filter_bytes(b"a\x1b]11;rgba:1e1e/2020/3030/ffff\x1b\\z"),
        super::super::decode_pending_input(b"az"),
        "an alpha component is part of the reply, not typing"
    );
    for bytes in [
        b"\x1b]x".as_slice(),
        b"\x1b]4;16;rgb:ff/ff/ff\x07",
        b"10;rgb:ff/ff/ff",
        b"\x1bx",
        b"\x1b[A",
    ] {
        assert_eq!(
            filter_bytes(bytes),
            super::super::decode_pending_input(bytes)
        );
    }
}

#[test]
fn replies_split_at_every_probe_deadline_boundary_are_consumed() {
    for reply in [
        b"\x1b]10;rgb:3c3c/3838/3636\x1b\\".as_slice(),
        b"\x1b]11;rgb:fbfb/f1f1/c7c7\x07",
        b"\x1b]4;8;rgb:9292/8383/7474\x1b\\",
    ] {
        for split in 0..=reply.len() {
            let (_, input) = super::super::split_responses_and_input(&reply[..split]);
            let mut filter = ColorReplyFilter::default();
            let mut output = Vec::new();
            for part in [input.as_slice(), &reply[split..]] {
                for event in super::super::decode_pending_input(part) {
                    filter
                        .push(event, Instant::now())
                        .for_each(|event| output.push(event));
                }
            }
            filter.expire().for_each(|event| output.push(event));
            assert!(output.is_empty(), "split {split}: {output:?}");
        }
    }
}

#[test]
fn reply_tail_survives_short_gaps_but_not_abandonment() {
    for terminator in [b"\x07".as_slice(), b"\x1b\\"] {
        for gap in [PREFIX_TIMEOUT * 3, REPLY_IDLE_TIMEOUT + PREFIX_TIMEOUT] {
            let mut filter = ColorReplyFilter::default();
            let mut output = Vec::new();
            let now = Instant::now();
            for event in super::super::decode_pending_input(b"\x1b]10;rgb:ffff/") {
                filter.push(event, now).for_each(|event| output.push(event));
            }
            assert!(filter.bytes.is_empty());
            assert!(
                !filter.pending.is_empty(),
                "the matched prefix stays held until the terminator"
            );
            assert_eq!(filter.deadline, Some(now + REPLY_IDLE_TIMEOUT));
            let tail = [b"aaaa/bbbb".as_slice(), terminator, b"z"].concat();
            for event in super::super::decode_pending_input(&tail) {
                filter
                    .push(event, now + gap)
                    .for_each(|event| output.push(event));
            }
            filter.expire().for_each(|event| output.push(event));
            let expected = if gap < REPLY_IDLE_TIMEOUT {
                b"z".as_slice()
            } else {
                tail.as_slice()
            };
            assert_eq!(output, super::super::decode_pending_input(expected));
        }
    }
}

#[test]
fn abandoned_reply_does_not_capture_later_hex_input() {
    for flush in [false, true] {
        let mut filter = ColorReplyFilter::default();
        let mut output = Vec::new();
        let now = Instant::now();
        for event in super::super::decode_pending_input(b"\x1b]10;rgb:ffff/") {
            filter.push(event, now).for_each(|event| output.push(event));
        }
        if flush {
            filter.expire().for_each(|event| output.push(event));
        }
        for event in super::super::decode_pending_input(b"abc123") {
            filter
                .push(event, now + REPLY_IDLE_TIMEOUT * 2)
                .for_each(|event| output.push(event));
        }
        assert_eq!(output, super::super::decode_pending_input(b"abc123"));
        assert!(filter.deadline.is_none());
    }
}

#[test]
fn malformed_reply_text_is_released_instead_of_held() {
    let output = filter_bytes(b"\x1b]10;not-a-color\x07z");
    let text = key_text(&output);
    assert!(text.contains("not-a-color"), "{text:?}");
    assert!(text.contains('z'), "{text:?}");
}

#[test]
fn continuously_unterminated_reply_has_a_total_time_limit() {
    let mut filter = ColorReplyFilter::default();
    let mut output = Vec::new();
    let now = Instant::now();
    for event in super::super::decode_pending_input(b"\x1b]10;") {
        filter.push(event, now).for_each(|event| output.push(event));
    }
    filter
        .push(Event::Key(KeyCode::Char('a').into()), now)
        .for_each(|event| output.push(event));
    assert!(filter.pending.is_empty());
    assert!(key_text(&output).contains('a'), "{output:?}");
    filter
        .push(
            Event::Key(KeyCode::Char('z').into()),
            now + Duration::from_millis(1),
        )
        .for_each(|event| output.push(event));
    assert!(key_text(&output).contains('z'), "{output:?}");
}

#[test]
fn new_escape_sequence_interrupts_a_truncated_reply() {
    for follow in [b"\x1b[A".as_slice(), b"\x1b]11;rgb:aa/bb/cc\x07z"] {
        let bytes = [b"\x1b]10;rgb:ffff/".as_slice(), follow].concat();
        let output = filter_bytes(&bytes);
        let text = key_text(&output);
        assert!(text.contains("rgb:ffff/"), "{text:?}");
        if follow.starts_with(b"\x1b]") {
            assert!(text.ends_with('z'), "{text:?}");
            assert!(!text.contains("aa/bb/cc"), "{text:?}");
        } else {
            assert!(output
                .iter()
                .any(|event| matches!(event, Event::Key(key) if key.code == KeyCode::Up)));
        }
    }
}

#[test]
fn confirmed_reply_does_not_replay_on_paste_or_special_key() {
    for event in [Event::Paste("text".into()), Event::Key(KeyCode::Up.into())] {
        let mut filter = ColorReplyFilter::default();
        let mut output = Vec::new();
        let now = Instant::now();
        for key in super::super::decode_pending_input(b"\x1b]10;rgb:ffff/") {
            filter.push(key, now).for_each(|event| output.push(event));
        }
        filter
            .push(event.clone(), now)
            .for_each(|event| output.push(event));
        assert_eq!(output.last(), Some(&event));
        assert!(key_text(&output).contains("rgb:ffff/"), "{output:?}");
        assert!(filter.deadline.is_none());
    }
}

#[test]
fn resize_preserves_confirmed_reply_and_original_deadline() {
    for terminator in [b"\x07".as_slice(), b"\x1b\\"] {
        let mut filter = ColorReplyFilter::default();
        let mut output = Vec::new();
        let now = Instant::now();
        for key in super::super::decode_pending_input(b"\x1b]10;rgb:ffff/") {
            filter.push(key, now).for_each(|event| output.push(event));
        }
        let deadline = filter.deadline;
        let resize = Event::Resize(120, 40);
        for step in 1..=3 {
            filter
                .push(resize.clone(), now + PREFIX_TIMEOUT * step)
                .for_each(|event| output.push(event));
            assert_eq!(
                filter.deadline, deadline,
                "resize must not reset or extend reply lifetime"
            );
        }
        let tail = [b"aaaa/bbbb".as_slice(), terminator, b"z"].concat();
        for key in super::super::decode_pending_input(&tail) {
            filter
                .push(key, now + PREFIX_TIMEOUT * 4)
                .for_each(|event| output.push(event));
        }
        filter.expire().for_each(|event| output.push(event));
        assert_eq!(
            output,
            vec![
                resize.clone(),
                resize.clone(),
                resize,
                Event::Key(KeyCode::Char('z').into())
            ]
        );
    }
}

#[test]
fn probe_handoff_preserves_escape_before_fragmented_reply() {
    for prefix in super::super::requested_reply_prefixes() {
        let reply = format!("{prefix}rgb:aaaa/bbbb/cccc\x1b\\");
        for split in prefix.len()..reply.len() {
            let raw = [b"\x1b".as_slice(), &reply.as_bytes()[..split]].concat();
            let (_, input) = super::super::split_responses_and_input(&raw);
            let pending = super::super::decode_pending_input(&input);
            assert_eq!(pending.first(), Some(&Event::Key(KeyCode::Esc.into())));
            let mut filter = ColorReplyFilter::default();
            let mut output = Vec::new();
            let now = Instant::now();
            for event in pending {
                filter.push(event, now).for_each(|event| output.push(event));
            }
            for event in super::super::decode_pending_input(&reply.as_bytes()[split..]) {
                filter
                    .push(event, now + PREFIX_TIMEOUT * 3)
                    .for_each(|event| output.push(event));
            }
            filter.expire().for_each(|event| output.push(event));
            assert_eq!(
                output,
                vec![Event::Key(KeyCode::Esc.into())],
                "prefix {prefix:?}, split {split}"
            );
        }
    }
}

#[test]
fn query_inventory_is_shared_with_late_reply_filter() {
    for prefix in super::super::requested_reply_prefixes() {
        let reply = format!("{prefix}#123456\x07z");
        assert_eq!(
            filter_bytes(reply.as_bytes()),
            super::super::decode_pending_input(b"z")
        );
        let (responses, input) = super::super::split_responses_and_input(reply.as_bytes());
        assert_eq!(input, b"z");
        assert_eq!(responses, reply.as_bytes()[..reply.len() - 1]);
    }
    assert_eq!(
        super::super::requested_reply_prefixes().len(),
        2 + super::super::PALETTE_QUERIES.len()
    );
}

#[test]
fn pending_escape_precedes_passthrough_events() {
    use ratatui::crossterm::event::{KeyEvent, MouseEvent, MouseEventKind};

    for event in [
        Event::Paste("text".into()),
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 3,
            row: 4,
            modifiers: KeyModifiers::NONE,
        }),
        Event::Resize(80, 24),
        Event::FocusGained,
        Event::Key(KeyEvent::new_with_kind(
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        )),
        Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        )),
    ] {
        for prefix in [b"\x1b".as_slice(), b"\x1b]"] {
            let mut filter = ColorReplyFilter::default();
            let mut output = Vec::new();
            let now = Instant::now();
            let mut expected = super::super::decode_pending_input(prefix);
            for key in expected.iter().cloned() {
                filter.push(key, now).for_each(|event| output.push(event));
            }
            filter
                .push(event.clone(), now)
                .for_each(|event| output.push(event));
            expected.push(event.clone());
            assert_eq!(output, expected);
            assert!(filter.bytes.is_empty());
            assert!(filter.pending.is_empty());
            assert!(filter.deadline.is_none());
        }
    }
}

#[test]
fn paste_and_non_key_events_are_not_consumed() {
    let mut filter = ColorReplyFilter::default();
    for event in [
        Event::Paste("\x1b]10;rgb:ff/ff/ff\x07".into()),
        Event::Resize(80, 24),
        Event::FocusGained,
    ] {
        let mut output = Vec::new();
        filter
            .push(event.clone(), Instant::now())
            .for_each(|event| output.push(event));
        assert_eq!(output, vec![event]);
    }
}

#[test]
fn truncated_replies_are_bounded_and_alt_bracket_is_replayed() {
    assert!(filter_bytes(b"\x1b]10;rgb:ffff/").is_empty());
    for bytes in [b"\x1b".as_slice(), b"\x1b]", b"\x1b]1"] {
        assert_eq!(
            filter_bytes(bytes),
            super::super::decode_pending_input(bytes)
        );
    }
    let oversized = format!("\x1b]10;rgb:{}", "a".repeat(4096));
    assert!(filter_bytes(oversized.as_bytes()).is_empty());
}

#[test]
fn mixed_replies_become_colors_without_leaking_into_keys() {
    let mut filter = ColorReplyFilter::default();
    let mut keys = Vec::new();
    let bytes = b"a\x1b]10;rgb:ff/00/00\x07\x1b]11;rgb:";
    for event in super::super::decode_pending_input(bytes) {
        filter
            .push(event, Instant::now())
            .for_each(|event| keys.push(event));
    }
    assert!(
        filter.take_colors().is_none(),
        "background is still partial"
    );
    assert_eq!(keys, super::super::decode_pending_input(b"a"));
    keys.clear();
    for event in super::super::decode_pending_input(b"00/00/ff\x07z\x1b]4;2;rgb:00/ff/00\x07") {
        filter
            .push(event, Instant::now())
            .for_each(|event| keys.push(event));
    }
    let colors = filter.take_colors().expect("fg and bg complete the probe");
    assert_eq!(colors.fg, [0xff, 0, 0]);
    assert_eq!(colors.bg, [0, 0, 0xff]);
    assert_eq!(colors.palette_mask, 1 << 2);
    assert_eq!(colors.palette[2], [0, 0xff, 0]);
    assert!(
        filter.take_colors().is_none(),
        "identical colors are not refreshed"
    );
    assert_eq!(keys, super::super::decode_pending_input(b"z"));
    let mut pasted = Vec::new();
    filter
        .push(
            Event::Paste("\x1b]10;rgb:01/02/03\x07".into()),
            Instant::now(),
        )
        .for_each(|event| pasted.push(event));
    assert!(matches!(pasted[0], Event::Paste(_)));
    assert!(filter.take_colors().is_none(), "paste is not a host reply");
}

#[test]
fn graphics_and_cell_size_replies_do_not_become_keys() {
    let asked = |graphics| super::super::set_host_reply_window(graphics, true);
    asked(true);
    let graphics = b"\x1b_Gi=1917;OK\x1b\\z";
    assert_eq!(
        filter_bytes(graphics),
        super::super::decode_pending_input(b"z")
    );
    asked(true);
    let refused = b"\x1b_Gi=1917;ENOTSUPPORTED\x1b\\";
    assert!(filter_bytes(refused).is_empty());
    asked(true);
    let partial = b"\x1b_Gi=1917;OK";
    assert!(filter_bytes(partial).is_empty());
    asked(false);
    let cell = b"\x1b[6;20;10t!";
    assert_eq!(filter_bytes(cell), super::super::decode_pending_input(b"!"));
    asked(false);
    assert_eq!(
        filter_bytes(b"\x1b[6;20;x!"),
        super::super::decode_pending_input(b"x!")
    );
    asked(false);
    let partial_cell = b"\x1b[6;20;10";
    assert!(filter_bytes(partial_cell).is_empty());
    super::super::set_host_reply_window(true, false);
    super::super::set_host_reply_window(false, false);
}

/// Alt+_ then G is typing (bash and zsh: insert last argument). Unless
/// Luvus just asked the terminal, nothing that looks like an answer is held.
#[test]
fn answer_look_alikes_are_typing_unless_luvus_asked() {
    super::super::set_host_reply_window(true, false);
    super::super::set_host_reply_window(false, false);
    for typed in [&b"\x1b_Gi=1917;OK\x1b\\z"[..], b"\x1b_Gx", b"\x1b[6;20;x!"] {
        assert_eq!(
            filter_bytes(typed),
            super::super::decode_pending_input(typed),
            "unasked look-alikes reach the pane unchanged"
        );
    }

    // One question, one answer: the window closes once the answer lands.
    super::super::set_host_reply_window(true, true);
    assert!(filter_bytes(b"\x1b_Gi=1917;OK\x1b\\").is_empty());
    let typed = b"\x1b_Gx";
    assert_eq!(
        filter_bytes(typed),
        super::super::decode_pending_input(typed)
    );
}
