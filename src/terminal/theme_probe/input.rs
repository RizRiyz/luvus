//! Consume late host color replies before Crossterm events become pane input.
//!
//! Crossterm 0.29 decodes OSC as Alt+] followed by ordinary keys (and ST as
//! Alt+\\). The startup probe is bounded, so replies can arrive after it returns,
//! including while Crossterm queries keyboard enhancement support. Keep this at
//! the shared input boundary: filtering only the raw probe bytes is too early.

use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

// Keep the ordinary key path allocation-free; only tentative OSC prefixes need
// buffering. Windows' host-input decoder remains independent of this Unix path.
enum DecodedEvents {
    None,
    One(Event),
    Many(Vec<Event>),
}

impl DecodedEvents {
    /// Emit decoded input in its original order without allocating on the single-event path.
    fn for_each(self, emit: impl FnMut(Event)) {
        match self {
            Self::None => {}
            Self::One(event) => std::iter::once(event).for_each(emit),
            Self::Many(events) => events.into_iter().for_each(emit),
        }
    }
}

// A bare Esc or Alt+] is released quickly. The idle limit starts only after
// the bytes match a requested reply prefix such as ESC ] 4 ; N ;.
const PREFIX_TIMEOUT: Duration = Duration::from_millis(40);
// Prefer normal input after an abandoned reply. This is an idle
// limit, not a startup sleep; only an unfinished reply arms the one-shot wait.
const REPLY_IDLE_TIMEOUT: Duration = Duration::from_secs(1);
// Even continuous unterminated traffic cannot hold the input route indefinitely.
const REPLY_MAX_DURATION: Duration = Duration::from_secs(2);

struct EncodedPress {
    bytes: [u8; 2],
    len: usize,
}

impl EncodedPress {
    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Reconstruct only the ASCII controls Crossterm 0.29 exposes for OSC replies:
/// Alt+] is ESC ], a body character is itself, and ST / BEL are Alt+\ / Ctrl+G.
fn encode_press(key: &ratatui::crossterm::event::KeyEvent) -> EncodedPress {
    let mut encoded = EncodedPress {
        bytes: [0; 2],
        len: 0,
    };
    match (key.code, key.modifiers) {
        (KeyCode::Esc, KeyModifiers::NONE) => {
            encoded.bytes[0] = 0x1b;
            encoded.len = 1;
        }
        (KeyCode::Char('g'), KeyModifiers::CONTROL) => {
            encoded.bytes[0] = 0x07;
            encoded.len = 1;
        }
        (KeyCode::Char(ch), KeyModifiers::ALT) if ch.is_ascii() => {
            encoded.bytes = [0x1b, ch as u8];
            encoded.len = 2;
        }
        (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) if ch.is_ascii() => {
            encoded.bytes[0] = ch as u8;
            encoded.len = 1;
        }
        _ => {}
    }
    encoded
}

/// A matched color reply continues only through `rgb:` / `rgba:` / `#` syntax or BEL/ST.
fn reply_event_continues(body: &[u8], bytes: &[u8], mut escape: bool) -> bool {
    let mut trial = body.to_vec();
    for byte in bytes {
        if *byte == 0x07 {
            return bytes.len() == 1;
        }
        if escape {
            return *byte == b'\\';
        }
        if *byte == 0x1b {
            escape = true;
            trial.push(*byte);
            continue;
        }
        trial.push(*byte);
        if !color_body_prefix(&trial) {
            return false;
        }
        escape = false;
    }
    true
}

fn color_body_prefix(body: &[u8]) -> bool {
    let body = body
        .iter()
        .copied()
        .take_while(|byte| *byte != 0x1b)
        .collect::<Vec<_>>();
    if body.is_empty() || body[0] == b'#' {
        return body.len() <= 13
            && body
                .get(1..)
                .is_none_or(|rest| rest.iter().all(|b| b.is_ascii_hexdigit()));
    }
    let lower = body
        .iter()
        .map(|byte| byte.to_ascii_lowercase())
        .collect::<Vec<_>>();
    // Some terminals add an alpha component: `rgba:rr/gg/bb/aa`.
    [(b"rgb:".as_slice(), 2), (b"rgba:".as_slice(), 3)]
        .into_iter()
        .any(|(head, separators)| {
            if lower.len() <= head.len() {
                return head.starts_with(&lower);
            }
            lower.strip_prefix(head).is_some_and(|value| {
                value
                    .iter()
                    .all(|byte| byte.is_ascii_hexdigit() || *byte == b'/')
                    && value.iter().filter(|byte| **byte == b'/').count() <= separators
            })
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReportKind {
    Color,
    Graphics,
    CellSize,
}

const HOST_REPORT_PREFIXES: [&[u8]; 2] = [b"\x1b_G", b"\x1b[6;"];

fn is_tracked_prefix(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    super::requested_reply_prefixes().iter().any(|prefix| {
        let prefix = prefix.as_bytes();
        prefix.starts_with(bytes) || bytes.starts_with(prefix)
    }) || HOST_REPORT_PREFIXES
        .iter()
        .enumerate()
        .any(|(index, prefix)| {
            (prefix.starts_with(bytes) || bytes.starts_with(prefix))
                && super::host_reply_expected(index == 0)
        })
}

/// Only an answer Luvus is waiting for is consumed. Any other `ESC _ G` or
/// `ESC [ 6 ;` is typing and reaches the pane unchanged.
fn host_report_kind(bytes: &[u8]) -> Option<ReportKind> {
    if bytes == b"\x1b_G" && super::host_reply_expected(true) {
        Some(ReportKind::Graphics)
    } else if bytes == b"\x1b[6;" && super::host_reply_expected(false) {
        Some(ReportKind::CellSize)
    } else {
        None
    }
}

#[derive(Default)]
enum ReplyState {
    #[default]
    Input,
    Prefix,
    // Once confirmed, no reply body or events are retained. Invalid and oversized
    // replies are consumed exactly like valid replies, never replayed as keys.
    Reply {
        escape: bool,
        until: Instant,
        kind: ReportKind,
    },
}

#[derive(Default)]
struct ColorReplyFilter {
    state: ReplyState,
    bytes: Vec<u8>,
    pending: Vec<Event>,
    deadline: Option<Instant>,
    reply_prefix: Vec<u8>,
    reply_body: Vec<u8>,
    colors: super::ColorAccumulator,
    emitted: Option<super::TerminalColors>,
}

impl ColorReplyFilter {
    /// Expire stale state before processing an arriving event, even when poll
    /// remains ready continuously. A matched color reply keeps its body. A bare
    /// Esc or Alt+] is released after the short prefix timeout.
    fn push(&mut self, event: Event, now: Instant) -> DecodedEvents {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            if matches!(self.state, ReplyState::Prefix) && self.event_extends_prefix(&event) {
                return self.push_current(event, now);
            }
            let expired = self.expire();
            let current = self.push_current(event, now);
            let mut events = Vec::new();
            expired.for_each(|event| events.push(event));
            current.for_each(|event| events.push(event));
            return DecodedEvents::Many(events);
        }
        self.push_current(event, now)
    }

    /// True when `event` keeps the held bytes inside a requested color reply.
    fn event_extends_prefix(&self, event: &Event) -> bool {
        let Event::Key(key) = event else {
            return false;
        };
        if key.kind != KeyEventKind::Press {
            return false;
        }
        let encoded = encode_press(key);
        let bytes = encoded.as_slice();
        if bytes.is_empty() {
            return false;
        }
        let mut next = self.bytes.clone();
        next.extend_from_slice(bytes);
        is_tracked_prefix(&next)
    }

    /// Reconstruct only ASCII control traffic exposed by Crossterm 0.29.
    fn push_current(&mut self, event: Event, now: Instant) -> DecodedEvents {
        let Event::Key(key) = &event else {
            // Resize comes from the host window, not the terminal byte stream.
            // It neither interrupts a confirmed OSC nor renews its deadline.
            if matches!(self.state, ReplyState::Reply { .. }) {
                if matches!(event, Event::Resize(..)) {
                    return DecodedEvents::One(event);
                }
                self.pending.push(event);
                return self.replay();
            }
            return self.passthrough(event);
        };
        if key.kind != KeyEventKind::Press {
            return self.passthrough(event);
        }
        let encoded = encode_press(key);
        let bytes = encoded.as_slice();
        if matches!(self.state, ReplyState::Reply { .. }) {
            let (mut escape, until, kind) = match self.state {
                ReplyState::Reply {
                    escape,
                    until,
                    kind,
                } => (escape, until, kind),
                _ => unreachable!(),
            };
            if bytes.is_empty() {
                if matches!(event, Event::Resize(..)) {
                    return DecodedEvents::One(event);
                }
                if kind == ReportKind::Color {
                    self.pending.push(event);
                    return self.replay();
                }
                return self.passthrough(event);
            }
            if kind == ReportKind::Color {
                if !reply_event_continues(&self.reply_body, bytes, escape) {
                    let released = self.replay();
                    let next = self.push_current(event, now);
                    let mut events = Vec::new();
                    released.for_each(|event| events.push(event));
                    next.for_each(|event| events.push(event));
                    return DecodedEvents::Many(events);
                }
                let mut escape_now = escape;
                for byte in bytes {
                    let terminate = *byte == 0x07 || (escape_now && *byte == b'\\');
                    self.reply_body.push(*byte);
                    if terminate {
                        self.finish_color_reply();
                        return DecodedEvents::None;
                    }
                    escape_now = *byte == 0x1b;
                }
                if let ReplyState::Reply { escape: slot, .. } = &mut self.state {
                    *slot = escape_now;
                }
                self.pending.push(event);
                self.deadline = Some((now + REPLY_IDLE_TIMEOUT).min(until));
                return DecodedEvents::None;
            }
            if kind == ReportKind::CellSize {
                if bytes
                    .iter()
                    .any(|byte| !byte.is_ascii_digit() && !matches!(*byte, b';' | b't'))
                {
                    self.clear();
                    return self.push_current(event, now);
                }
                self.reply_body.extend_from_slice(bytes);
                if bytes.contains(&b't') {
                    // Only the initial bounded raw query can establish geometry.
                    // Crossterm discards complete late CSI t reports; event
                    // reconstruction is not a raw path.
                    self.clear();
                    return DecodedEvents::None;
                }
                self.deadline = Some((now + REPLY_IDLE_TIMEOUT).min(until));
                return DecodedEvents::None;
            }
            for byte in bytes {
                let terminate = *byte == 0x07 || (escape && *byte == b'\\');
                if !terminate
                    && (escape || (*byte == 0x1b && bytes.len() == 2 && bytes[1] != b'\\'))
                {
                    self.clear();
                    return self.push_current(event, now);
                }
                self.reply_body.push(*byte);
                if terminate {
                    self.finish_host_report(kind);
                    return DecodedEvents::None;
                }
                escape = *byte == 0x1b;
            }
            if let ReplyState::Reply { escape: slot, .. } = &mut self.state {
                *slot = escape;
            }
            self.deadline = Some((now + REPLY_IDLE_TIMEOUT).min(until));
            return DecodedEvents::None;
        }
        if self.pending.is_empty() && !is_tracked_prefix(bytes) {
            return DecodedEvents::One(event);
        }
        if self.bytes == b"\x1b" && (bytes == b"\x1b]" || bytes == b"\x1b_" || bytes == b"\x1b[") {
            // Crossterm exposes an independent Esc followed by OSC as Esc,
            // Alt+]. Release only the first key; keep framing the reply.
            let first = self.replay();
            let next = self.push_current(event, now);
            let mut events = Vec::new();
            first.for_each(|event| events.push(event));
            next.for_each(|event| events.push(event));
            return DecodedEvents::Many(events);
        }
        self.bytes.extend_from_slice(bytes);
        self.pending.push(event);
        if !bytes.is_empty() {
            let prefixes = super::requested_reply_prefixes();
            if prefixes
                .iter()
                .any(|prefix| prefix.as_bytes() == self.bytes)
            {
                self.reply_prefix = std::mem::take(&mut self.bytes);
                self.reply_body.clear();
                // Keep the introducer keys. A byte that cannot belong to a
                // color reply releases them; BEL/ST drops them.
                self.state = ReplyState::Reply {
                    escape: false,
                    until: now + REPLY_MAX_DURATION,
                    kind: ReportKind::Color,
                };
                self.deadline = Some(now + REPLY_IDLE_TIMEOUT);
                return DecodedEvents::None;
            }
            if let Some(kind) = host_report_kind(&self.bytes) {
                self.reply_prefix = std::mem::take(&mut self.bytes);
                self.reply_body.clear();
                self.state = ReplyState::Reply {
                    escape: false,
                    until: now + REPLY_MAX_DURATION,
                    kind,
                };
                self.deadline = Some(now + REPLY_IDLE_TIMEOUT);
                return DecodedEvents::None;
            }
            if prefixes
                .iter()
                .any(|prefix| prefix.as_bytes().starts_with(&self.bytes))
                || HOST_REPORT_PREFIXES
                    .iter()
                    .any(|prefix| prefix.starts_with(&self.bytes))
            {
                // A bare ESC ] is not yet \x1b]10;, \x1b]11;, or \x1b]4;N;.
                // Hold it only for the short prefix timeout.
                self.state = ReplyState::Prefix;
                self.deadline = Some(now + PREFIX_TIMEOUT);
                return DecodedEvents::None;
            }
        }
        self.replay()
    }

    /// A poll timeout. A bare ESC ] uses the short prefix timeout. A matched
    /// `\x1b]10;`, `\x1b]11;`, or `\x1b]4;N;` reply waits for its terminator.
    fn expire_deadline(&mut self, _now: Instant) -> DecodedEvents {
        self.expire()
    }

    /// Abandon confirmed control traffic, or release an unconfirmed key prefix.
    fn expire(&mut self) -> DecodedEvents {
        if matches!(self.state, ReplyState::Reply { .. }) {
            self.clear();
            DecodedEvents::None
        } else {
            self.replay()
        }
    }

    /// Preserve order for tentative keys; confirmed reply bytes are not keys.
    fn passthrough(&mut self, event: Event) -> DecodedEvents {
        if matches!(self.state, ReplyState::Reply { .. }) {
            self.clear();
        }
        if self.pending.is_empty() {
            return DecodedEvents::One(event);
        }
        self.pending.push(event);
        self.replay()
    }

    /// A finished Kitty or cell-size report is never replayed as keys.
    fn finish_host_report(&mut self, kind: ReportKind) {
        let mut sequence = std::mem::take(&mut self.reply_prefix);
        sequence.append(&mut self.reply_body);
        if kind == ReportKind::Graphics {
            super::note_graphics_reply(&sequence);
        }
        // One question, one answer: later look-alikes are typing again.
        super::set_host_reply_window(kind == ReportKind::Graphics, false);
        self.clear();
    }

    /// Parse one finished OSC reply. Invalid bodies are discarded, not keyed.
    fn finish_color_reply(&mut self) {
        let mut sequence = std::mem::take(&mut self.reply_prefix);
        sequence.append(&mut self.reply_body);
        self.colors.push_sequence(&sequence);
        self.clear();
    }

    /// Newly completed foreground and background, once. An identical follow-up
    /// reply must not ask the server to refresh again.
    fn take_colors(&mut self) -> Option<super::TerminalColors> {
        let next = self.colors.complete()?;
        if self.emitted.as_ref() == Some(&next) {
            return None;
        }
        self.emitted = Some(next.clone());
        Some(next)
    }

    /// Reset reply framing. Parsed host colors survive a later palette slot.
    fn clear(&mut self) {
        self.state = ReplyState::Input;
        self.bytes.clear();
        self.pending.clear();
        self.deadline = None;
        self.reply_prefix.clear();
        self.reply_body.clear();
    }

    /// Release only tentative events unchanged and cancel their deadline.
    fn replay(&mut self) -> DecodedEvents {
        self.state = ReplyState::Input;
        self.bytes.clear();
        self.deadline = None;
        DecodedEvents::Many(std::mem::take(&mut self.pending))
    }
}

/// One stdin owner for ordinary, federated, and monolithic Unix clients.
/// Block indefinitely while idle; use one-shot deadlines only for pending traffic.
pub(crate) fn run_input_loop(
    pending: Vec<Event>,
    partial: super::ColorAccumulator,
    mut send: impl FnMut(Event) -> bool,
    mut send_colors: impl FnMut(super::TerminalColors) -> bool,
) {
    let mut filter = ColorReplyFilter {
        colors: partial,
        ..ColorReplyFilter::default()
    };
    let mut pending = pending.into_iter();
    let mut query_until = None;
    loop {
        let decoded = if let Some(event) = pending.next() {
            filter.push(event, Instant::now())
        } else {
            if let Some(deadline) = filter.deadline {
                match event::poll(deadline.saturating_duration_since(Instant::now())) {
                    Ok(true) => {}
                    Ok(false) => {
                        let mut keep_going = true;
                        filter
                            .expire_deadline(Instant::now())
                            .for_each(|event| keep_going = keep_going && send(event));
                        if !keep_going || !emit_colors(&mut filter, &mut send_colors) {
                            return;
                        }
                        continue;
                    }
                    Err(_) => return,
                }
            }
            let Ok(event) = event::read() else {
                return;
            };
            filter.push(event, Instant::now())
        };
        let mut keep_going = true;
        decoded.for_each(|event| {
            if matches!(event, Event::FocusGained) {
                maybe_requery_host_colors(&mut query_until);
            }
            keep_going = keep_going && send(event);
        });
        if !keep_going || !emit_colors(&mut filter, &mut send_colors) {
            return;
        }
    }
}

fn emit_colors(
    filter: &mut ColorReplyFilter,
    send_colors: &mut impl FnMut(super::TerminalColors) -> bool,
) -> bool {
    match filter.take_colors() {
        Some(colors) => send_colors(colors),
        None => true,
    }
}

/// Re-query OSC 10/11/4 when focus returns. Crossterm 0.29 never completes
/// `CSI ?997`, so DEC 2031 notifications cannot be read without wedging input.
/// A nested client does not query; the outer client owns the host terminal.
fn maybe_requery_host_colors(query_until: &mut Option<Instant>) {
    if std::env::var_os("LUVUS_ENV").as_deref() == Some(std::ffi::OsStr::new("1")) {
        return;
    }
    let now = Instant::now();
    if query_until.is_some_and(|until| now < until) {
        return;
    }
    *query_until = Some(now + Duration::from_millis(80));
    let mut stdout = std::io::stdout().lock();
    let _ = std::io::Write::write_all(&mut stdout, super::color_query_sequence().as_bytes());
    let _ = std::io::Write::flush(&mut stdout);
}

#[cfg(test)]
mod tests {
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
}
