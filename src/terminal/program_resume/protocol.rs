//! Bounded OSC framing, authentication and field validation.
use super::*;
use sha2::{Digest, Sha256};

const KNOWN_NEEDS: &[&str] = &["pid", "time", "mac", "argv", "cwd", "clear", "need"];
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Frame {
    #[default]
    Ground,
    Escape {
        report: bool,
    },
    Osc(usize),
    Body,
    Discard {
        bel: bool,
    },
}

#[derive(Clone, Debug, Default)]
pub(super) struct Stream {
    frame: Frame,
    body: Vec<u8>,
}

impl Stream {
    pub(super) fn feed(&mut self, mut bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut reports = Vec::new();
        loop {
            if matches!(self.frame, Frame::Ground) {
                let skip = bytes
                    .iter()
                    .position(|byte| *byte == 0x1b)
                    .unwrap_or(bytes.len());
                bytes = &bytes[skip..];
            }
            let Some((&byte, rest)) = bytes.split_first() else {
                break;
            };
            bytes = rest;
            let frame = self.frame;
            if matches!(
                (frame, byte),
                (Frame::Escape { report: true }, b'\\') | (Frame::Body, 7)
            ) {
                let terminator = if byte == 7 { 1 } else { 2 };
                if OPEN.len() + self.body.len() + terminator <= SEQUENCE_LIMIT {
                    reports.push(std::mem::take(&mut self.body));
                }
                self.body.clear();
                self.frame = Frame::Ground;
                continue;
            }
            if matches!(frame, Frame::Escape { .. }) || matches!(byte, 7 | 0x18 | 0x1a) {
                self.body.clear();
            }
            self.frame = match (frame, byte) {
                (_, 0x1b) => Frame::Escape {
                    report: matches!(frame, Frame::Body),
                },
                (Frame::Escape { .. }, b']') => Frame::Osc(2),
                (Frame::Escape { .. }, b'P' | b'X' | b'^' | b'_') => Frame::Discard { bel: false },
                (Frame::Ground | Frame::Escape { .. }, _) | (_, 0x18 | 0x1a) => Frame::Ground,
                (Frame::Discard { bel: false }, _) => frame,
                (_, 7) => Frame::Ground,
                (Frame::Osc(index), byte) if byte == OPEN[index] && index + 1 == OPEN.len() => {
                    Frame::Body
                }
                (Frame::Osc(index), byte) if byte == OPEN[index] => Frame::Osc(index + 1),
                (Frame::Body, _) if OPEN.len() + self.body.len() + 1 < SEQUENCE_LIMIT => {
                    self.body.push(byte);
                    Frame::Body
                }
                _ => Frame::Discard { bel: true },
            };
        }
        reports
    }
}

pub(super) fn authenticate(body: &[u8], token: &str, now: u64) -> Option<Report> {
    let end = body.len().checked_sub(b":mac=".len() + 64)?;
    let (signed, suffix) = body.split_at(end);
    let sent = suffix.strip_prefix(b":mac=")?;
    if !mac_matches(signed, token, sent) {
        return None;
    }
    let time = number(envelope(signed, b"time=")?)?;
    if now.abs_diff(time) > CLOCK_SKEW {
        return None;
    }
    let pid = number(envelope(signed, b"pid=")?)?;
    let action = std::str::from_utf8(signed).ok().and_then(parse_action);
    Some(Report { pid, time, action })
}

fn parse_action(body: &str) -> Option<ReportAction> {
    let mut seen = HashSet::from(["mac"]);
    let mut argv = None;
    let mut cwd = None;
    let mut clear = false;
    for pair in body.split(':') {
        let (key, value) = pair.split_once('=')?;
        if key.is_empty()
            || !key.bytes().all(|byte| byte.is_ascii_lowercase())
            || !seen.insert(key)
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.,+/=-".contains(&byte))
        {
            return None;
        }
        match key {
            "argv" => {
                let args = value
                    .split(',')
                    .take(MAX_ARGS + 1)
                    .map(decode_text)
                    .collect::<Option<Vec<_>>>()?;
                if args.is_empty() || args.len() > MAX_ARGS || !command_name(&args[0]) {
                    return None;
                }
                argv = Some(args);
            }
            "cwd" => {
                let dir = decode_text(value)?;
                if !Path::new(&dir).is_absolute() {
                    return None;
                }
                cwd = Some(dir);
            }
            "clear" if value == "1" => clear = true,
            "clear" => return None,
            "need" if !value.split(',').all(|key| KNOWN_NEEDS.contains(&key)) => return None,
            _ => {}
        }
    }
    match (clear, argv) {
        (true, None) if cwd.is_none() => Some(ReportAction::Clear),
        (false, Some(argv)) => Some(ReportAction::Command { argv, cwd }),
        _ => None,
    }
}

fn envelope<'a>(body: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut values = body
        .split(|byte| *byte == b':')
        .filter_map(|pair| pair.strip_prefix(key));
    let first = values.next()?;
    values.all(|value| value == first).then_some(first)
}

fn number<T: std::str::FromStr>(bytes: &[u8]) -> Option<T> {
    if bytes
        .first()
        .is_none_or(|byte| !matches!(byte, b'1'..=b'9'))
        || !bytes.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

pub(super) fn mac_matches(body: &[u8], token: &str, sent: &[u8]) -> bool {
    let mut hasher = Sha256::new();
    hasher.update(body);
    hasher.update(b":");
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();
    if sent.len() != 64
        || !sent
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return false;
    }
    let mut difference = 0_u8;
    for (index, byte) in digest.iter().enumerate() {
        let high = hex_value(sent[index * 2]);
        let low = hex_value(sent[index * 2 + 1]);
        let decoded = (high << 4) | low;
        difference |= decoded ^ byte;
    }
    difference == 0
}

fn hex_value(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        _ => 0xff,
    }
}

pub(super) fn command_name(value: &str) -> bool {
    if value.is_empty() || value.starts_with('-') {
        return false;
    }
    let path = Path::new(value);
    if path.is_absolute() {
        return path.components().all(|component| {
            matches!(
                component,
                Component::RootDir | Component::Normal(_) | Component::Prefix(_)
            )
        });
    }
    !value.chars().any(std::path::is_separator)
        && matches!(path.components().next(), Some(Component::Normal(_)))
}

fn decode_text(value: &str) -> Option<String> {
    let mut padded = value.to_string();
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    let bytes = decode_base64(&padded)?;
    let canonical = encode_base64(&bytes);
    if value != canonical && value != canonical.trim_end_matches('=') {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    (!text.chars().any(char::is_control)).then_some(text)
}

fn decode_base64(value: &str) -> Option<Vec<u8>> {
    fn digit(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    if value.is_empty() {
        return Some(Vec::new());
    }
    let bytes = value.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.as_chunks::<4>().0 {
        let mut sextets = [0_u8; 4];
        let mut pad = 0_u8;
        for (index, byte) in chunk.iter().copied().enumerate() {
            if byte == b'=' {
                if index < 2 {
                    return None;
                }
                pad += 1;
            } else if pad != 0 {
                return None;
            } else {
                sextets[index] = digit(byte)?;
            }
        }
        let acc = (u32::from(sextets[0]) << 18)
            | (u32::from(sextets[1]) << 12)
            | (u32::from(sextets[2]) << 6)
            | u32::from(sextets[3]);
        if pad == 1 && acc & 0xff != 0 || pad == 2 && acc & 0xffff != 0 {
            return None;
        }
        out.push((acc >> 16) as u8);
        if pad < 2 {
            out.push((acc >> 8) as u8);
        }
        if pad == 0 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

pub(super) fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let mut acc = 0_u32;
        for (index, byte) in chunk.iter().enumerate() {
            acc |= u32::from(*byte) << (16 - 8 * index);
        }
        for index in 0..=chunk.len() {
            out.push(ALPHABET[((acc >> (18 - 6 * index)) & 0x3f) as usize] as char);
        }
        for _ in chunk.len()..3 {
            out.push('=');
        }
    }
    out
}
