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
mod tests;
