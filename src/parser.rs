//! VT byte stream parser.
//!
//! The parser is independent of any terminal implementation and can be fed
//! arbitrary PTY read chunks. Events borrow parser, input, or call-local
//! storage only for the duration of the `emit` call.

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const C1_ST: u8 = 0x9c;
const CSI_LIMIT: usize = 512;
const OSC_LIMIT: usize = 8192;
pub(crate) const OSC52_MAX_BYTES: usize = 8 * 1024 * 1024;
// "52;c;" plus the padded base64 representation of the text.
const OSC52_LIMIT: usize = 5 + OSC52_MAX_BYTES.div_ceil(3) * 4;
const APC_LIMIT: usize = 8 * 1024 * 1024;
const REQUEST_LIMIT: usize = 32;
const BUFFER_RETAIN_LIMIT: usize = 64 * 1024;
pub(crate) const WIDE_BATCH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event<'a> {
    Print(char),
    Ascii(&'a [u8]),
    AsciiLine(&'a [u8]),
    Wide(&'a [char]),
    Unicode(&'a [char]),
    Control(u8),
    Escape { intermediate: u8, final_byte: u8 },
    Csi { params: &'a [u8], final_byte: u8 },
    Osc(&'a [u8]),
    Graphics(&'a [u8]),
    CancelGraphics,
    RequestStatus(&'a [u8]),
}

#[derive(Default)]
pub struct Parser {
    state: State,
    intermediate: u8,
    string_escape: bool,
    overflow: bool,
    buffer: Vec<u8>,
    utf8: [u8; 4],
    have: u8,
    need: u8,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    Escape,
    Csi,
    Osc,
    Apc,
    Dcs,
    Ignore,
}

impl Parser {
    pub fn advance(&mut self, bytes: &[u8], mut emit: impl FnMut(Event<'_>)) {
        let mut i = 0;
        let mut chars = ['\0'; WIDE_BATCH];
        while i < bytes.len() {
            let b = bytes[i];

            // An unfinished UTF-8 sequence cannot absorb a non-continuation
            // byte. Emit a replacement for the partial sequence and process
            // the current byte again in the normal state machine.
            if self.have != 0 && b & 0xc0 != 0x80 {
                self.have = 0;
                self.need = 0;
                emit(Event::Print('\u{fffd}'));
                continue;
            }

            // CAN and SUB cancel whatever sequence or string is in progress.
            if b == CAN || b == SUB {
                if self.graphics_active() {
                    emit(Event::CancelGraphics);
                }
                self.enter(State::Ground);
                i += 1;
                continue;
            }

            if matches!(
                self.state,
                State::Osc | State::Apc | State::Dcs | State::Ignore
            ) {
                if self.string_escape {
                    if b == b'\\' {
                        // ST, possibly split across input chunks.
                        self.finish_string(&mut emit);
                        i += 1;
                        continue;
                    }
                    // ESC did not start ST. The string is aborted and this
                    // byte begins (or continues) a new escape sequence.
                    if self.graphics_active() {
                        emit(Event::CancelGraphics);
                    }
                    self.enter(State::Escape);
                } else {
                    if b == ESC {
                        self.string_escape = true;
                        i += 1;
                        continue;
                    }
                    if (self.state == State::Osc && b == BEL)
                        || (self.state != State::Osc && b == C1_ST)
                    {
                        self.finish_string(&mut emit);
                        i += 1;
                        continue;
                    }
                    match self.state {
                        State::Osc => {
                            if b >= 0x20 && b != 0x7f {
                                let start = i;
                                let mut end = i;
                                while end < bytes.len() {
                                    let c = bytes[end];
                                    if c == ESC || c == BEL || c == CAN || c == SUB {
                                        break;
                                    }
                                    if c >= 0x20 && c != 0x7f {
                                        end += 1;
                                    } else {
                                        break;
                                    }
                                }
                                self.capture_osc(&bytes[start..end]);
                                i = end;
                            } else {
                                i += 1;
                            }
                        }
                        State::Apc => {
                            if self.buffer.is_empty() {
                                if b >= 0x20 && b != 0x7f {
                                    if b == b'G' {
                                        self.buffer.push(b'G');
                                    } else {
                                        self.enter(State::Ignore);
                                    }
                                }
                                i += 1;
                            } else if b >= 0x20 && b != 0x7f {
                                let start = i;
                                let mut end = i;
                                while end < bytes.len() {
                                    let c = bytes[end];
                                    if c == ESC || c == CAN || c == SUB || c == C1_ST {
                                        break;
                                    }
                                    if c >= 0x20 && c != 0x7f {
                                        end += 1;
                                    } else {
                                        break;
                                    }
                                }
                                let run = &bytes[start..end];
                                if run.len() > APC_LIMIT - self.buffer.len() {
                                    emit(Event::CancelGraphics);
                                    self.enter(State::Ignore);
                                } else {
                                    self.buffer.extend_from_slice(run);
                                }
                                i = end;
                            } else {
                                i += 1;
                            }
                        }
                        State::Dcs => match self.buffer.len() {
                            0 => {
                                if b == b'$' {
                                    self.buffer.push(b'$');
                                } else {
                                    self.enter(State::Ignore);
                                }
                                i += 1;
                            }
                            1 => {
                                if b == b'q' {
                                    self.buffer.push(b'q');
                                } else {
                                    self.enter(State::Ignore);
                                }
                                i += 1;
                            }
                            _ => {
                                let start = i;
                                let mut end = i;
                                while end < bytes.len() {
                                    let c = bytes[end];
                                    if c == ESC || c == CAN || c == SUB || c == C1_ST {
                                        break;
                                    }
                                    end += 1;
                                }
                                let run = &bytes[start..end];
                                if run.len() > REQUEST_LIMIT - self.buffer.len() {
                                    self.enter(State::Ignore);
                                } else {
                                    self.buffer.extend_from_slice(run);
                                }
                                i = end;
                            }
                        },
                        State::Ignore => {
                            let mut end = i;
                            while end < bytes.len() {
                                let c = bytes[end];
                                if c == ESC || c == CAN || c == SUB || c == C1_ST {
                                    break;
                                }
                                end += 1;
                            }
                            i = if end > i { end } else { i + 1 };
                        }
                        _ => unreachable!(),
                    }
                    continue;
                }
            }

            if b == ESC {
                // Complete CSI with no embedded controls borrows the input directly;
                // all other cases fall back to the original state machine.
                if self.state == State::Ground && bytes.get(i + 1) == Some(&b'[') {
                    let start = i + 2;
                    let mut end = start;
                    while end < bytes.len()
                        && end - start < CSI_LIMIT
                        && (0x20..=0x3f).contains(&bytes[end])
                    {
                        end += 1;
                    }
                    if end < bytes.len() && (0x40..=0x7e).contains(&bytes[end]) {
                        emit(Event::Csi {
                            params: &bytes[start..end],
                            final_byte: bytes[end],
                        });
                        i = end + 1;
                        continue;
                    }
                }
                self.enter(State::Escape);
                i += 1;
                continue;
            }

            // NUL and DEL are ignored everywhere outside control strings.
            if b == 0 || b == 0x7f {
                i += 1;
                continue;
            }

            // C0 controls execute without leaving the current state, so a
            // control embedded in CSI does not split the sequence.
            if b < 0x20 {
                emit(Event::Control(b));
                i += 1;
                continue;
            }

            match self.state {
                State::Ground => {
                    if b < 0x80 {
                        // Consume consecutive printable ASCII lines here; a
                        // non-CRLF tail falls back to Ascii without rescanning.
                        loop {
                            let rest = &bytes[i..];
                            let len = ascii_run(rest);
                            if rest[len..].starts_with(b"\r\n") {
                                emit(Event::AsciiLine(&rest[..len]));
                                i += len + 2;
                                if i >= bytes.len() || !is_printable(bytes[i]) {
                                    break;
                                }
                            } else {
                                emit(Event::Ascii(&rest[..len]));
                                i += len;
                                break;
                            }
                        }
                    } else if self.have == 0 {
                        let count = decode_wide(&bytes[i..], &mut chars);
                        if count > 0 {
                            emit(Event::Wide(&chars[..count]));
                            i += count * 3;
                        } else {
                            let (count, used) = decode_unicode(&bytes[i..], &mut chars);
                            if count > 0 {
                                emit(Event::Unicode(&chars[..count]));
                                i += used;
                            } else {
                                match utf8_len(b) {
                                    Some(need) => {
                                        self.utf8[0] = b;
                                        self.have = 1;
                                        self.need = need;
                                    }
                                    None => emit(Event::Print('\u{fffd}')),
                                }
                                i += 1;
                            }
                        }
                    } else {
                        // The loop entry check guarantees a continuation byte.
                        self.utf8[self.have as usize] = b;
                        self.have += 1;
                        i += 1;
                        if self.have == self.need {
                            let decoded = std::str::from_utf8(&self.utf8[..self.need as usize])
                                .ok()
                                .and_then(|s| s.chars().next())
                                .unwrap_or('\u{fffd}');
                            self.have = 0;
                            self.need = 0;
                            emit(Event::Print(decoded));
                        }
                    }
                }
                State::Escape => {
                    if (0x20..=0x2f).contains(&b) {
                        self.intermediate = if self.intermediate == 0 { b } else { 0xff };
                        i += 1;
                        continue;
                    }

                    let intermediate = self.intermediate;
                    match (intermediate, b) {
                        (0, b'[') => self.enter(State::Csi),
                        (0, b']') => self.enter(State::Osc),
                        (0, b'_') => self.enter(State::Apc),
                        (0, b'P') => self.enter(State::Dcs),
                        (0, b'^' | b'X') => self.enter(State::Ignore),
                        _ => {
                            self.enter(State::Ground);
                            emit(Event::Escape {
                                intermediate,
                                final_byte: b,
                            });
                        }
                    }
                    i += 1;
                }
                State::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        if !self.overflow {
                            emit(Event::Csi {
                                params: &self.buffer,
                                final_byte: b,
                            });
                        }
                        self.enter(State::Ground);
                        i += 1;
                    } else if b < 0x40 {
                        let start = i;
                        let mut end = i;
                        while end < bytes.len() && (0x20..=0x3f).contains(&bytes[end]) {
                            end += 1;
                        }
                        self.capture(&bytes[start..end], CSI_LIMIT);
                        i = end;
                    } else {
                        // Bytes above the final range invalidate the CSI.
                        self.overflow = true;
                        i += 1;
                    }
                }
                State::Osc | State::Apc | State::Dcs | State::Ignore => unreachable!(),
            }
        }
    }

    fn enter(&mut self, state: State) {
        self.state = state;
        self.intermediate = 0;
        self.string_escape = false;
        self.overflow = false;
        self.have = 0;
        self.need = 0;
        if self.buffer.capacity() > BUFFER_RETAIN_LIMIT {
            self.buffer = Vec::new();
        } else {
            self.buffer.clear();
        }
    }

    fn capture_osc(&mut self, bytes: &[u8]) {
        // The command prefix can straddle PTY reads, including a large final read.
        let prefix = 3usize.saturating_sub(self.buffer.len()).min(bytes.len());
        self.capture(&bytes[..prefix], OSC_LIMIT);
        let limit = if self.buffer.starts_with(b"52;") {
            OSC52_LIMIT
        } else {
            OSC_LIMIT
        };
        self.capture(&bytes[prefix..], limit);
    }

    fn capture(&mut self, bytes: &[u8], limit: usize) {
        if self.overflow || bytes.is_empty() {
            return;
        }
        let remaining = limit.saturating_sub(self.buffer.len());
        if bytes.len() > remaining {
            self.buffer.extend_from_slice(&bytes[..remaining]);
            self.overflow = true;
        } else {
            self.buffer.extend_from_slice(bytes);
        }
    }

    fn graphics_active(&self) -> bool {
        self.state == State::Apc && self.buffer.first() == Some(&b'G')
    }

    fn finish_string(&mut self, emit: &mut impl FnMut(Event<'_>)) {
        if !self.overflow {
            match self.state {
                State::Osc => emit(Event::Osc(&self.buffer)),
                State::Apc if self.buffer.first() == Some(&b'G') => {
                    emit(Event::Graphics(&self.buffer[1..]));
                }
                State::Dcs if self.buffer.starts_with(b"$q") => {
                    emit(Event::RequestStatus(&self.buffer[2..]));
                }
                _ => {}
            }
        }
        self.enter(State::Ground);
    }
}

fn utf8_len(first: u8) -> Option<u8> {
    match first {
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

/// Common width-2 characters (CJK, kana, Hangul, fullwidth/CJK punctuation).
///
/// These ranges match `unicode_width::UnicodeWidthChar::width() == Some(2)`
/// for the pinned unicode-width version; the exhaustive test in terminal.rs
/// guards it.
#[inline]
pub(crate) fn wide_two(cp: u32) -> bool {
    matches!(
        cp,
        0x3000..=0x3002
            | 0x3008..=0x3011
            | 0x3014..=0x301B
            | 0x3041..=0x3096
            | 0x30A1..=0x30FA
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7A3
            | 0xFF01..=0xFF60
    )
}

#[inline]
fn decode_three(b0: u8, b1: u8, b2: u8) -> Option<(u32, char)> {
    if !(0xe0..=0xef).contains(&b0) || b1 & 0xc0 != 0x80 || b2 & 0xc0 != 0x80 {
        return None;
    }
    let cp = (u32::from(b0 & 0x0f) << 12) | (u32::from(b1 & 0x3f) << 6) | u32::from(b2 & 0x3f);
    if cp < 0x800 {
        return None;
    }
    let ch = char::from_u32(cp)?;
    Some((cp, ch))
}

fn decode_wide(bytes: &[u8], out: &mut [char; WIDE_BATCH]) -> usize {
    let mut len = 0;
    let mut i = 0;
    // Every current `wide_two` range is in U+3000..=U+FF60, so a canonical
    // encoding is exactly three bytes; continuation bits, overlong rejection
    // and `wide_two` prove the decoded scalar is valid.
    while len < WIDE_BATCH && i + 3 <= bytes.len() {
        let b0 = bytes[i];
        if !(0xe3..=0xef).contains(&b0) {
            break;
        }
        let Some((cp, ch)) = decode_three(b0, bytes[i + 1], bytes[i + 2]) else {
            break;
        };
        if !wide_two(cp) {
            break;
        }
        out[len] = ch;
        len += 1;
        i += 3;
    }
    len
}

fn decode_unicode(bytes: &[u8], out: &mut [char; WIDE_BATCH]) -> (usize, usize) {
    let mut count = 0;
    let mut used = 0;
    while count < WIDE_BATCH && used < bytes.len() {
        let b0 = bytes[used];
        if b0 < 0x80 {
            break;
        }
        let (ch, len) = match b0 {
            0xc2..=0xdf => {
                if used + 2 > bytes.len() {
                    break;
                }
                let b1 = bytes[used + 1];
                if b1 & 0xc0 != 0x80 {
                    break;
                }
                let cp = (u32::from(b0 & 0x1f) << 6) | u32::from(b1 & 0x3f);
                let Some(ch) = char::from_u32(cp) else {
                    break;
                };
                (ch, 2)
            }
            0xe0..=0xef => {
                if used + 3 > bytes.len() {
                    break;
                }
                let Some((_, ch)) = decode_three(b0, bytes[used + 1], bytes[used + 2]) else {
                    break;
                };
                (ch, 3)
            }
            0xf0..=0xf4 => {
                if used + 4 > bytes.len() {
                    break;
                }
                let (b1, b2, b3) = (bytes[used + 1], bytes[used + 2], bytes[used + 3]);
                if b1 & 0xc0 != 0x80 || b2 & 0xc0 != 0x80 || b3 & 0xc0 != 0x80 {
                    break;
                }
                let cp = (u32::from(b0 & 0x07) << 18)
                    | (u32::from(b1 & 0x3f) << 12)
                    | (u32::from(b2 & 0x3f) << 6)
                    | u32::from(b3 & 0x3f);
                if cp < 0x10000 {
                    break;
                }
                let Some(ch) = char::from_u32(cp) else {
                    break;
                };
                (ch, 4)
            }
            _ => break,
        };
        out[count] = ch;
        count += 1;
        used += len;
    }
    (count, used)
}

fn is_printable(byte: u8) -> bool {
    (0x20..=0x7e).contains(&byte)
}

fn printable_word(word: u64) -> bool {
    const HIGH: u64 = 0x8080_8080_8080_8080;
    const SPACE: u64 = 0x2020_2020_2020_2020;
    const ONE: u64 = 0x0101_0101_0101_0101;

    // High-bit bytes are always rejected. Subtraction can borrow into higher
    // lanes for a byte below 0x20, but that byte still sets its own flag, so
    // spurious flags elsewhere cannot hide a violation. Adding one flags 0x7f;
    // a carry into the next lane only happens for 0xff, already rejected above.
    let high = word & HIGH;
    let below_space = word.wrapping_sub(SPACE) & !word & HIGH;
    let above_tilde = word.wrapping_add(ONE) & HIGH;
    high | below_space | above_tilde == 0
}

fn ascii_run(bytes: &[u8]) -> usize {
    let (chunks, tail) = bytes.as_chunks::<8>();
    let mut i = 0;
    for &chunk in chunks {
        if !printable_word(u64::from_le_bytes(chunk)) {
            let rest = &bytes[i..];
            return i + rest
                .iter()
                .position(|&b| !is_printable(b))
                .unwrap_or(rest.len());
        }
        i += 8;
    }
    i + tail
        .iter()
        .position(|&b| !is_printable(b))
        .unwrap_or(tail.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum OwnedEvent {
        Print(char),
        Control(u8),
        Escape { intermediate: u8, final_byte: u8 },
        Csi { params: Vec<u8>, final_byte: u8 },
        Osc(Vec<u8>),
        Graphics(Vec<u8>),
        CancelGraphics,
        RequestStatus(Vec<u8>),
    }

    fn own(events: &mut Vec<OwnedEvent>, event: Event<'_>) {
        match event {
            Event::Print(c) => events.push(OwnedEvent::Print(c)),
            Event::Ascii(bytes) => {
                events.extend(bytes.iter().map(|&byte| OwnedEvent::Print(byte as char)));
            }
            Event::AsciiLine(bytes) => {
                events.extend(bytes.iter().map(|&byte| OwnedEvent::Print(byte as char)));
                events.push(OwnedEvent::Control(b'\r'));
                events.push(OwnedEvent::Control(b'\n'));
            }
            Event::Wide(chars) => {
                events.extend(chars.iter().map(|&ch| OwnedEvent::Print(ch)));
            }
            Event::Unicode(chars) => {
                events.extend(chars.iter().map(|&ch| OwnedEvent::Print(ch)));
            }
            Event::Control(byte) => events.push(OwnedEvent::Control(byte)),
            Event::Escape {
                intermediate,
                final_byte,
            } => events.push(OwnedEvent::Escape {
                intermediate,
                final_byte,
            }),
            Event::Csi { params, final_byte } => events.push(OwnedEvent::Csi {
                params: params.to_vec(),
                final_byte,
            }),
            Event::Osc(data) => events.push(OwnedEvent::Osc(data.to_vec())),
            Event::Graphics(data) => events.push(OwnedEvent::Graphics(data.to_vec())),
            Event::CancelGraphics => events.push(OwnedEvent::CancelGraphics),
            Event::RequestStatus(data) => events.push(OwnedEvent::RequestStatus(data.to_vec())),
        }
    }

    fn feed(parser: &mut Parser, bytes: &[u8]) -> Vec<OwnedEvent> {
        let mut events = Vec::new();
        parser.advance(bytes, |event| own(&mut events, event));
        events
    }

    fn feed_all(parser: &mut Parser, chunks: &[&[u8]]) -> Vec<OwnedEvent> {
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(feed(parser, chunk));
        }
        events
    }

    #[test]
    fn every_byte_matches_whole_and_every_split() {
        let mut stream = Vec::new();
        stream.extend_from_slice(b"plain ASCII\x07\x00\x7f\x01");
        stream.extend_from_slice(
            b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!~\x1f\x7f\x80",
        );
        stream.extend_from_slice("中文测试🙂".as_bytes());
        stream.extend_from_slice("中🙂".repeat(40).as_bytes());
        stream.extend_from_slice(b"\x1b7\x1b(B\x1b #8");
        stream.extend_from_slice(b"\x1b[38:2::10:\x0720;30m");
        stream.extend_from_slice(b"\x1b]0;");
        stream.extend_from_slice("标题🙂".as_bytes());
        stream.extend_from_slice(b"\x07\x1b]2;split\x1b\\");
        stream.extend_from_slice(b"\x1bPqnot text\x1b\\\x1bP$q\"p\x1b\\");
        stream.extend_from_slice(b"\x1b_Ga=q,i=9;AAAA\x1b\\\x1b_Gz\x9c\x1b_unknown\x1b\\");
        stream.extend_from_slice(b"\x1b_Gcut\x1b[6n\x1b_Gpart\x18ok\x1b_Gpart\x1a!");
        stream.extend_from_slice(b"\x1b^private\x1b\\\x1bXstring\x1b\\");
        stream.extend_from_slice(b"\x1bPabc\x9c");
        stream.extend_from_slice(b"\xe4\xb8A\xffB\xe0\x80\x80C");
        stream.extend_from_slice(b"\x1b[1;2\x18ok\x1b]discard\x1a!");
        stream.extend_from_slice(b"\x1b[6n\x1b]end\x1b\\x");

        let mut whole_parser = Parser::default();
        let whole = feed(&mut whole_parser, &stream);

        let mut byte_parser = Parser::default();
        let mut bytewise = Vec::new();
        for byte in &stream {
            bytewise.extend(feed(&mut byte_parser, std::slice::from_ref(byte)));
        }
        assert_eq!(whole, bytewise);

        for split in 0..=stream.len() {
            let mut parser = Parser::default();
            let events = feed_all(&mut parser, &[&stream[..split], &stream[split..]]);
            assert_eq!(whole, events, "split at byte {split}");
        }
    }

    #[test]
    fn utf8_spans_chunks_and_invalid_sequences_are_replaced() {
        let mut parser = Parser::default();
        assert_eq!(feed(&mut parser, b"\xe4\xb8"), vec![]);
        assert_eq!(feed(&mut parser, b"\xad"), vec![OwnedEvent::Print('中')]);

        let mut parser = Parser::default();
        assert_eq!(feed(&mut parser, b"\xf0\x9f"), vec![]);
        assert_eq!(
            feed(&mut parser, b"\x98\x80"),
            vec![OwnedEvent::Print('😀')]
        );

        let mut parser = Parser::default();
        assert_eq!(feed(&mut parser, b"\xe4"), vec![]);
        assert_eq!(feed(&mut parser, b"\xb8"), vec![]);
        assert_eq!(
            feed(&mut parser, b"A"),
            vec![OwnedEvent::Print('\u{fffd}'), OwnedEvent::Print('A')]
        );

        let events = feed(&mut Parser::default(), b"\xe4\xb8\x1b[6n");
        assert_eq!(
            events,
            vec![
                OwnedEvent::Print('\u{fffd}'),
                OwnedEvent::Csi {
                    params: b"6".to_vec(),
                    final_byte: b'n',
                },
            ]
        );

        let events = feed(&mut Parser::default(), b"\xffB\xc0\x80C");
        assert_eq!(
            events,
            vec![
                OwnedEvent::Print('\u{fffd}'),
                OwnedEvent::Print('B'),
                OwnedEvent::Print('\u{fffd}'),
                OwnedEvent::Print('\u{fffd}'),
                OwnedEvent::Print('C'),
            ]
        );

        let events = feed(
            &mut Parser::default(),
            b"\xe0\x80\x80\xed\xa0\x80\xf4\x90\x80\x80",
        );
        assert_eq!(events, vec![OwnedEvent::Print('\u{fffd}'); 3]);
    }

    #[test]
    fn csi_spans_chunks_with_embedded_controls_and_limits() {
        let mut parser = Parser::default();
        assert_eq!(feed(&mut parser, b"\x1b[38:2::10:"), vec![]);
        assert_eq!(
            feed(&mut parser, b"20\x07:30m"),
            vec![
                OwnedEvent::Control(BEL),
                OwnedEvent::Csi {
                    params: b"38:2::10:20:30".to_vec(),
                    final_byte: b'm',
                },
            ]
        );

        let events = feed(&mut Parser::default(), b"\x1b[1\x00\r\x7f;2m");
        assert_eq!(
            events,
            vec![
                OwnedEvent::Control(b'\r'),
                OwnedEvent::Csi {
                    params: b"1;2".to_vec(),
                    final_byte: b'm',
                },
            ]
        );

        let mut seq = b"\x1b[".to_vec();
        seq.extend_from_slice(&vec![b'1'; 512]);
        seq.push(b'm');
        let mut parser = Parser::default();
        let events = feed_all(&mut parser, &[&seq[..300], &seq[300..]]);
        assert_eq!(
            events,
            vec![OwnedEvent::Csi {
                params: vec![b'1'; 512],
                final_byte: b'm',
            }]
        );

        let mut seq = b"\x1b[".to_vec();
        seq.extend_from_slice(&vec![b'1'; 513]);
        seq.extend_from_slice(b"mok");
        let split = 2 + 512;
        let mut parser = Parser::default();
        let events = feed_all(&mut parser, &[&seq[..split], &seq[split..]]);
        assert_eq!(events, vec![OwnedEvent::Print('o'), OwnedEvent::Print('k')]);

        let events = feed(&mut Parser::default(), b"\x1b[1;2\x1b[6n");
        assert_eq!(
            events,
            vec![OwnedEvent::Csi {
                params: b"6".to_vec(),
                final_byte: b'n',
            }]
        );

        let mut parser = Parser::default();
        assert_eq!(feed(&mut parser, b"\x1b[1;2\x1b"), vec![]);
        assert_eq!(
            feed(&mut parser, b"[6n"),
            vec![OwnedEvent::Csi {
                params: b"6".to_vec(),
                final_byte: b'n',
            }]
        );

        let events = feed(&mut Parser::default(), b"\x1b[12\x80m\x1b[6n");
        assert_eq!(
            events,
            vec![OwnedEvent::Csi {
                params: b"6".to_vec(),
                final_byte: b'n',
            }]
        );
    }

    fn assert_chunked_consistent(stream: &[u8]) {
        let whole = feed(&mut Parser::default(), stream);
        let mut bytewise = Vec::new();
        let mut parser = Parser::default();
        for byte in stream {
            bytewise.extend(feed(&mut parser, std::slice::from_ref(byte)));
        }
        assert_eq!(whole, bytewise, "bytewise mismatch");
        for split in 0..=stream.len() {
            let mut parser = Parser::default();
            let events = feed_all(&mut parser, &[&stream[..split], &stream[split..]]);
            assert_eq!(whole, events, "split at {split}");
        }
    }

    #[test]
    fn complete_csi_fast_path_matches_chunks_and_boundaries() {
        let mut stream = Vec::new();
        for byte in 0x20..=0x3f {
            stream.extend_from_slice(&[ESC, b'[', byte, b'm']);
        }
        for final_byte in 0x40..=0x7e {
            stream.extend_from_slice(&[ESC, b'[', b'1', final_byte]);
        }
        assert_chunked_consistent(&stream);

        let mut cases: Vec<Vec<u8>> = vec![
            b"\x1b[m".to_vec(),
            b"\x1b[6n".to_vec(),
            b"\x1b[6nok".to_vec(),
            b"\x1b[38:2::10:20:30m".to_vec(),
            b"\x1b[?1049h\x1b[?25l\x1b[6n".to_vec(),
            b"\x1b[1\x00\r\x7f;2m".to_vec(),
            b"\x1b[1;2\x18A".to_vec(),
            b"\x1b[1;2\x1aA".to_vec(),
            b"\x1b[1;2\x1b[6n".to_vec(),
            b"\x1b[12\x80m\x1b[6n".to_vec(),
            b"\x1b[12\xffmok".to_vec(),
            b"\x1b[".to_vec(),
            b"\x1b[6".to_vec(),
            b"\xe4\xb8\x1b[6n".to_vec(),
        ];
        let mut max = b"\x1b[".to_vec();
        max.resize(2 + CSI_LIMIT, b'1');
        max.push(b'm');
        cases.push(max);
        let mut over = b"\x1b[".to_vec();
        over.resize(2 + CSI_LIMIT + 1, b'1');
        over.extend_from_slice(b"mok");
        cases.push(over);
        let mut max_control = b"\x1b[".to_vec();
        max_control.resize(2 + CSI_LIMIT, b'1');
        max_control.extend_from_slice(b"\rm");
        cases.push(max_control);
        for case in cases {
            assert_chunked_consistent(&case);
        }
    }

    #[test]
    fn osc_bel_st_chinese_payload_and_limits() {
        let mut seq = b"\x1b]0;".to_vec();
        seq.extend_from_slice("终端标题🙂".as_bytes());
        seq.push(BEL);
        seq.push(b'x');
        let mut expected_payload = b"0;".to_vec();
        expected_payload.extend_from_slice("终端标题🙂".as_bytes());
        assert_eq!(
            feed(&mut Parser::default(), &seq),
            vec![OwnedEvent::Osc(expected_payload), OwnedEvent::Print('x')]
        );

        let mut parser = Parser::default();
        assert_eq!(feed(&mut parser, b"\x1b]2;abc\x1b"), vec![]);
        assert_eq!(
            feed(&mut parser, b"\\ok"),
            vec![
                OwnedEvent::Osc(b"2;abc".to_vec()),
                OwnedEvent::Print('o'),
                OwnedEvent::Print('k'),
            ]
        );

        let events = feed(&mut Parser::default(), b"\x1b]a\x00\x01b\x7fc\x1b\\");
        assert_eq!(events, vec![OwnedEvent::Osc(b"abc".to_vec())]);

        let mut parser = Parser::default();
        let mut events = feed(&mut parser, b"\x1b]2;\xe4\xb8");
        events.extend(feed(&mut parser, b"\x9c\xe4\xba"));
        events.extend(feed(&mut parser, b"\xac\x07!"));
        let mut title = b"2;".to_vec();
        title.extend_from_slice("东京".as_bytes());
        assert_eq!(events, vec![OwnedEvent::Osc(title), OwnedEvent::Print('!')]);

        let mut seq = b"\x1b]".to_vec();
        seq.extend_from_slice(&vec![b'A'; 8192]);
        seq.push(BEL);
        let mut parser = Parser::default();
        let events = feed_all(&mut parser, &[&seq[..5000], &seq[5000..]]);
        assert_eq!(events, vec![OwnedEvent::Osc(vec![b'A'; 8192])]);

        let mut seq = b"\x1b]".to_vec();
        seq.extend_from_slice(&vec![b'A'; 8193]);
        let split = 2 + 8192;
        let mut parser = Parser::default();
        assert_eq!(feed(&mut parser, &seq[..split]), vec![]);
        assert_eq!(feed(&mut parser, &seq[split..]), vec![]);
        assert_eq!(feed(&mut parser, b"\x1b"), vec![]);
        assert_eq!(
            feed(&mut parser, b"\\ok"),
            vec![OwnedEvent::Print('o'), OwnedEvent::Print('k')]
        );
        assert_eq!(
            feed(&mut parser, b"\x1b]next\x07"),
            vec![OwnedEvent::Osc(b"next".to_vec())]
        );
    }

    #[test]
    fn osc52_drops_an_oversized_packet_and_recovers_after_st() {
        let mut parser = Parser::default();
        assert!(feed(&mut parser, b"\x1b]52;c;").is_empty());
        let block = [b'A'; 16384];
        for _ in 0..=OSC52_LIMIT / block.len() {
            assert!(feed(&mut parser, &block).is_empty());
        }
        assert_eq!(
            feed(&mut parser, b"\x1b\\\x1b]2;ok\x07"),
            vec![OwnedEvent::Osc(b"2;ok".to_vec())]
        );
        assert!(parser.buffer.capacity() <= OSC_LIMIT);
    }

    #[test]
    fn unknown_strings_are_ignored_until_st() {
        let mut parser = Parser::default();
        let mut events = Vec::new();
        let mut expected = Vec::new();
        for intro in *b"P_^X" {
            let mut head = vec![ESC];
            head.push(intro);
            head.extend_from_slice("opaque\x07\n".as_bytes());
            head.extend_from_slice("中文".as_bytes());
            head.push(ESC);
            events.extend(feed(&mut parser, &head));
            events.extend(feed(&mut parser, b"\\!"));
            expected.push(OwnedEvent::Print('!'));

            let mut head = vec![ESC];
            head.push(intro);
            head.extend_from_slice(b"opaque\x9c!");
            events.extend(feed(&mut parser, &head));
            expected.push(OwnedEvent::Print('!'));
        }
        assert_eq!(events, expected);

        let events = feed(&mut Parser::default(), b"\x1bPabc\x1b[6n\x1bXdata\x1bA");
        assert_eq!(
            events,
            vec![
                OwnedEvent::Csi {
                    params: b"6".to_vec(),
                    final_byte: b'n',
                },
                OwnedEvent::Escape {
                    intermediate: 0,
                    final_byte: b'A',
                },
            ]
        );
    }

    #[test]
    fn escape_intermediates_and_controls() {
        let events = feed(&mut Parser::default(), b"\x1b7\x1b(B\x1b #8\x1b([\x1b\x1bA");
        assert_eq!(
            events,
            vec![
                OwnedEvent::Escape {
                    intermediate: 0,
                    final_byte: b'7',
                },
                OwnedEvent::Escape {
                    intermediate: b'(',
                    final_byte: b'B',
                },
                OwnedEvent::Escape {
                    intermediate: 0xff,
                    final_byte: b'8',
                },
                OwnedEvent::Escape {
                    intermediate: b'(',
                    final_byte: b'[',
                },
                OwnedEvent::Escape {
                    intermediate: 0,
                    final_byte: b'A',
                },
            ]
        );

        let events = feed(&mut Parser::default(), b"a\x00\x01\x07\x7fb");
        assert_eq!(
            events,
            vec![
                OwnedEvent::Print('a'),
                OwnedEvent::Control(1),
                OwnedEvent::Control(BEL),
                OwnedEvent::Print('b'),
            ]
        );
    }

    #[test]
    fn cancel_bytes_abort_partial_sequences_and_utf8() {
        let events = feed(&mut Parser::default(), b"A\x18B\x1aC");
        assert_eq!(
            events,
            vec![
                OwnedEvent::Print('A'),
                OwnedEvent::Print('B'),
                OwnedEvent::Print('C'),
            ]
        );

        let mut parser = Parser::default();
        assert_eq!(feed(&mut parser, b"\x1b[1;2"), vec![]);
        assert_eq!(feed(&mut parser, b"\x181"), vec![OwnedEvent::Print('1')]);

        let mut parser = Parser::default();
        assert_eq!(feed(&mut parser, b"\x1b]discard"), vec![]);
        assert_eq!(
            feed(&mut parser, b"\x18ok"),
            vec![OwnedEvent::Print('o'), OwnedEvent::Print('k')]
        );

        let events = feed(&mut Parser::default(), b"\x1bPdata\x18ok\x1b_apc\x1a!");
        assert_eq!(
            events,
            vec![
                OwnedEvent::Print('o'),
                OwnedEvent::Print('k'),
                OwnedEvent::Print('!'),
            ]
        );

        let events = feed(&mut Parser::default(), b"\xe4\x18A");
        assert_eq!(
            events,
            vec![OwnedEvent::Print('\u{fffd}'), OwnedEvent::Print('A')]
        );

        let events = feed(&mut Parser::default(), b"\x1b\x18X");
        assert_eq!(events, vec![OwnedEvent::Print('X')]);

        let events = feed(&mut Parser::default(), b"\x1b[12\x1aA");
        assert_eq!(events, vec![OwnedEvent::Print('A')]);

        let events = feed(&mut Parser::default(), b"\x1b]late\x1b\x18A");
        assert_eq!(events, vec![OwnedEvent::Print('A')]);
    }

    #[test]
    fn ascii_runs_stop_at_controls_del_and_non_ascii() {
        let mut parser = Parser::default();
        let mut step = 0;
        parser.advance(
            b"a b~\x07cd\x7f\xe4\xb8\xad!ef\x18gh\x1aij\x1b[6n\xffkl",
            |event| {
                match step {
                    0 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"a b~")),
                    1 => assert!(matches!(event, Event::Control(7))),
                    2 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"cd")),
                    3 => assert!(matches!(event, Event::Wide(chars) if chars == ['中'])),
                    4 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"!ef")),
                    5 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"gh")),
                    6 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"ij")),
                    7 => assert!(matches!(
                        event,
                        Event::Csi { params, final_byte }
                            if params == b"6" && final_byte == b'n'
                    )),
                    8 => assert!(matches!(event, Event::Print('\u{fffd}'))),
                    9 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"kl")),
                    _ => panic!("unexpected event {event:?}"),
                }
                step += 1;
            },
        );
        assert_eq!(step, 10);
    }

    #[test]
    fn graphics_apc_chunks_st_and_cancel() {
        let mut parser = Parser::default();
        assert_eq!(feed(&mut parser, b"\x1b_"), vec![]);
        assert_eq!(feed(&mut parser, b"Ga=q,i=9;"), vec![]);
        assert_eq!(feed(&mut parser, b"AAAA\x1b"), vec![]);
        assert_eq!(
            feed(&mut parser, b"\\ok"),
            vec![
                OwnedEvent::Graphics(b"a=q,i=9;AAAA".to_vec()),
                OwnedEvent::Print('o'),
                OwnedEvent::Print('k'),
            ]
        );

        let events = feed(&mut Parser::default(), b"\x1b_Gmore\x9c!");
        assert_eq!(
            events,
            vec![
                OwnedEvent::Graphics(b"more".to_vec()),
                OwnedEvent::Print('!'),
            ]
        );

        let events = feed(
            &mut Parser::default(),
            b"\x1b_G\x1b\\\x1b_\x1b\\\x1b_unknown\x1b\\!",
        );
        assert_eq!(
            events,
            vec![OwnedEvent::Graphics(Vec::new()), OwnedEvent::Print('!')]
        );

        let events = feed(&mut Parser::default(), b"\x1b_Gcut\x1b[6n");
        assert_eq!(
            events,
            vec![
                OwnedEvent::CancelGraphics,
                OwnedEvent::Csi {
                    params: b"6".to_vec(),
                    final_byte: b'n',
                },
            ]
        );

        let events = feed(&mut Parser::default(), b"\x1b_Gcut\x1bA");
        assert_eq!(
            events,
            vec![
                OwnedEvent::CancelGraphics,
                OwnedEvent::Escape {
                    intermediate: 0,
                    final_byte: b'A',
                },
            ]
        );

        for cancel in [CAN, SUB] {
            let mut seq = b"\x1b_Gcut".to_vec();
            seq.push(cancel);
            seq.extend_from_slice(b"ok");
            assert_eq!(
                feed(&mut Parser::default(), &seq),
                vec![
                    OwnedEvent::CancelGraphics,
                    OwnedEvent::Print('o'),
                    OwnedEvent::Print('k'),
                ]
            );
        }

        let events = feed(&mut Parser::default(), b"\x1b_unknown\x18\x1b_Gcut\x1a!");
        assert_eq!(
            events,
            vec![OwnedEvent::CancelGraphics, OwnedEvent::Print('!')]
        );

        let mut parser = Parser::default();
        assert_eq!(feed(&mut parser, b"\x1b_Gcut\x1b"), vec![]);
        assert_eq!(
            feed(&mut parser, b"[6n"),
            vec![
                OwnedEvent::CancelGraphics,
                OwnedEvent::Csi {
                    params: b"6".to_vec(),
                    final_byte: b'n',
                },
            ]
        );
    }

    #[test]
    fn graphics_limit_and_large_buffer_release() {
        let payload_len = APC_LIMIT - 1;
        {
            let mut seq = Vec::with_capacity(payload_len + 4);
            seq.extend_from_slice(b"\x1b_G");
            seq.resize(3 + payload_len, b'A');
            seq.push(C1_ST);
            let split = 3 + 4096;
            let mut parser = Parser::default();
            parser.advance(&seq[..split], |event| {
                panic!("unexpected early event: {event:?}")
            });
            let mut seen = 0;
            parser.advance(&seq[split..], |event| {
                let Event::Graphics(data) = event else {
                    panic!("expected graphics, got {event:?}");
                };
                assert_eq!(data.len(), payload_len);
                assert!(data.iter().all(|&byte| byte == b'A'));
                seen += 1;
            });
            assert_eq!(seen, 1);
            assert!(parser.buffer.capacity() <= BUFFER_RETAIN_LIMIT);
        }
        {
            let mut parser = Parser::default();
            let mut maxed = Vec::with_capacity(3 + payload_len);
            maxed.extend_from_slice(b"\x1b_G");
            maxed.resize(3 + payload_len, b'A');
            assert_eq!(feed(&mut parser, &maxed), vec![]);
            assert_eq!(feed(&mut parser, b"A"), vec![OwnedEvent::CancelGraphics]);
            assert_eq!(feed(&mut parser, b"\x1b"), vec![]);
            assert_eq!(
                feed(&mut parser, b"\\ok"),
                vec![OwnedEvent::Print('o'), OwnedEvent::Print('k')]
            );
            assert!(parser.buffer.capacity() <= BUFFER_RETAIN_LIMIT);
        }
    }

    #[test]
    fn dcs_request_status_prefix_limit_and_8bit_st() {
        let mut parser = Parser::default();
        assert_eq!(feed(&mut parser, b"\x1bP$"), vec![]);
        assert_eq!(feed(&mut parser, b"q\"p\x1b"), vec![]);
        assert_eq!(
            feed(&mut parser, b"\\!"),
            vec![
                OwnedEvent::RequestStatus(b"\"p".to_vec()),
                OwnedEvent::Print('!'),
            ]
        );

        let events = feed(&mut Parser::default(), b"\x1bP$q\x9c!");
        assert_eq!(
            events,
            vec![
                OwnedEvent::RequestStatus(Vec::new()),
                OwnedEvent::Print('!'),
            ]
        );

        let max_payload = REQUEST_LIMIT - 2;
        let mut seq = b"\x1bP$q".to_vec();
        seq.extend_from_slice(&vec![b'A'; max_payload]);
        seq.extend_from_slice(b"\x9c!");
        let mut parser = Parser::default();
        let events = feed_all(&mut parser, &[&seq[..7], &seq[7..]]);
        assert_eq!(
            events,
            vec![
                OwnedEvent::RequestStatus(vec![b'A'; max_payload]),
                OwnedEvent::Print('!'),
            ]
        );

        let mut seq = b"\x1bP$q".to_vec();
        seq.extend_from_slice(&vec![b'A'; max_payload + 1]);
        seq.extend_from_slice(b"\x1b\\!");
        assert_eq!(
            feed(&mut Parser::default(), &seq),
            vec![OwnedEvent::Print('!')]
        );

        let events = feed(
            &mut Parser::default(),
            b"\x1bP$xignored\x9c\x1bPqignored\x1b\\\x1bP$qabc\x18ok",
        );
        assert_eq!(events, vec![OwnedEvent::Print('o'), OwnedEvent::Print('k')]);

        let events = feed(&mut Parser::default(), b"\x1bP$qab\x1b[6n");
        assert_eq!(
            events,
            vec![OwnedEvent::Csi {
                params: b"6".to_vec(),
                final_byte: b'n',
            }]
        );
    }

    #[test]
    fn ascii_swar_covers_boundaries_and_short_runs() {
        for byte in 0u8..=0xff {
            for lane in 0..8 {
                let mut word = [b' '; 8];
                word[lane] = byte;
                let expected = (0x20..=0x7e).contains(&byte);
                assert_eq!(
                    printable_word(u64::from_le_bytes(word)),
                    expected,
                    "byte {byte:#x} at lane {lane}"
                );
            }
        }
        for bad in [0x00, 0x1f, 0x7f, 0x80, 0x81, 0xff] {
            for pos in [0usize, 1, 7, 8, 9, 15, 16, 17, 31, 63] {
                let mut data = vec![b'A'; 64];
                data[pos] = bad;
                assert_eq!(ascii_run(&data), pos, "bad {bad:#x} at {pos}");
            }
            assert!(!printable_word(u64::from_le_bytes([bad; 8])));
        }
        for byte in [0x20, 0x7e] {
            let data = vec![byte; 20];
            assert_eq!(ascii_run(&data), 20);
            assert!(printable_word(u64::from_le_bytes([byte; 8])));
        }
        assert_eq!(ascii_run(b"abc\x1bdef"), 3);
        assert_eq!(ascii_run(b"abcdefgh\x7f"), 8);
        assert_eq!(ascii_run(b"abcdefghij\x80"), 10);

        let input = b"0123456789abcdefghijklmnopqrstuvwxyz\x7f!";
        let mut parser = Parser::default();
        let mut step = 0;
        parser.advance(input, |event| {
            match step {
                0 => assert!(matches!(
                    event,
                    Event::Ascii(bytes)
                        if bytes == b"0123456789abcdefghijklmnopqrstuvwxyz"
                )),
                1 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"!")),
                _ => panic!("unexpected event {event:?}"),
            }
            step += 1;
        });
        assert_eq!(step, 2);
    }

    #[test]
    fn unicode_and_wide_batches_use_print_only_for_fallback() {
        let mut step = 0;
        Parser::default().advance("ab中文🙂cd".as_bytes(), |event| {
            match step {
                0 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"ab")),
                1 => assert!(matches!(event, Event::Wide(chars) if chars == ['中', '文'])),
                2 => assert!(matches!(event, Event::Unicode(chars) if chars == ['🙂'])),
                3 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"cd")),
                _ => panic!("unexpected event {event:?}"),
            }
            step += 1;
        });
        assert_eq!(step, 4);

        let mut step = 0;
        Parser::default().advance("中文\x07🙂\x7f文".as_bytes(), |event| {
            match step {
                0 => assert!(matches!(event, Event::Wide(chars) if chars == ['中', '文'])),
                1 => assert!(matches!(event, Event::Control(7))),
                2 => assert!(matches!(event, Event::Unicode(chars) if chars == ['🙂'])),
                3 => assert!(matches!(event, Event::Wide(chars) if chars == ['文'])),
                _ => panic!("unexpected event {event:?}"),
            }
            step += 1;
        });
        assert_eq!(step, 4);

        let mut parser = Parser::default();
        parser.advance(b"\xe4\xb8", |event| panic!("unexpected event {event:?}"));
        let mut seen = 0;
        parser.advance(b"\xad", |event| {
            assert!(matches!(event, Event::Print('中')));
            seen += 1;
        });
        assert_eq!(seen, 1);

        let mut parser = Parser::default();
        parser.advance(b"\xf0\x9f", |event| panic!("unexpected event {event:?}"));
        let mut seen = 0;
        parser.advance(b"\x99\x82", |event| {
            assert!(matches!(event, Event::Print('🙂')));
            seen += 1;
        });
        assert_eq!(seen, 1);

        let mut seen = 0;
        Parser::default().advance(b"\xff", |event| {
            assert!(matches!(event, Event::Print('\u{fffd}')));
            seen += 1;
        });
        assert_eq!(seen, 1);
    }

    #[test]
    fn unicode_limit_preserves_chunks_and_character_boundaries() {
        let text = "🙂🚀".repeat(120);
        let mut parser = Parser::default();
        let mut rebuilt = String::new();
        let mut events = 0;
        parser.advance(text.as_bytes(), |event| {
            let Event::Unicode(part) = event else {
                panic!("unexpected event {event:?}");
            };
            assert!(part.len() <= WIDE_BATCH);
            rebuilt.extend(part.iter().copied());
            events += 1;
        });
        assert_eq!(rebuilt, text);
        assert!(events > 1);

        let whole = feed(&mut Parser::default(), text.as_bytes());
        assert_eq!(whole.len(), text.chars().count());
        let mut parser = Parser::default();
        let mut bytewise = Vec::new();
        for byte in text.as_bytes() {
            bytewise.extend(feed(&mut parser, std::slice::from_ref(byte)));
        }
        assert_eq!(whole, bytewise);
    }

    #[test]
    fn large_invalid_utf8_is_linear_and_preserves_fallback() {
        let input = vec![0xff_u8; 200_000];
        let mut parser = Parser::default();
        let mut errors = 0usize;
        parser.advance(&input, |event| {
            assert!(matches!(event, Event::Print('\u{fffd}')));
            errors += 1;
        });
        assert_eq!(errors, input.len());

        let input = b"\xe4\xb8\xad\xff".repeat(50_000);
        let mut parser = Parser::default();
        let mut wide = 0usize;
        let mut errors = 0usize;
        parser.advance(&input, |event| match event {
            Event::Wide(chars) => {
                assert_eq!(chars, ['中']);
                wide += 1;
            }
            Event::Print('\u{fffd}') => errors += 1,
            other => panic!("unexpected event {other:?}"),
        });
        assert_eq!(wide, 50_000);
        assert_eq!(errors, 50_000);

        let mut input = "中".repeat(50_000).into_bytes();
        input.push(0xff);
        let mut parser = Parser::default();
        let mut chars = 0usize;
        let mut errors = 0usize;
        parser.advance(&input, |event| match event {
            Event::Wide(wide) => chars += wide.len(),
            Event::Print('\u{fffd}') => errors += 1,
            other => panic!("unexpected event {other:?}"),
        });
        assert_eq!(chars, 50_000);
        assert_eq!(errors, 1);

        let input = "中a".repeat(50_000);
        let mut parser = Parser::default();
        let mut wides = 0usize;
        let mut asciis = 0usize;
        parser.advance(input.as_bytes(), |event| match event {
            Event::Wide(chars) => {
                assert_eq!(chars, ['中']);
                wides += 1;
            }
            Event::Ascii(bytes) => {
                assert_eq!(bytes, b"a");
                asciis += 1;
            }
            other => panic!("unexpected event {other:?}"),
        });
        assert_eq!(wides, 50_000);
        assert_eq!(asciis, 50_000);

        let input = b"\xf0\x9f\x99\x82\xff".repeat(50_000);
        let mut parser = Parser::default();
        let mut unicode = 0usize;
        let mut errors = 0usize;
        parser.advance(&input, |event| match event {
            Event::Unicode(chars) => {
                assert_eq!(chars, ['🙂']);
                unicode += 1;
            }
            Event::Print('\u{fffd}') => errors += 1,
            other => panic!("unexpected event {other:?}"),
        });
        assert_eq!(unicode, 50_000);
        assert_eq!(errors, 50_000);

        let mut input = "🙂".repeat(50_000).into_bytes();
        input.push(0xff);
        let mut parser = Parser::default();
        let mut chars = 0usize;
        let mut errors = 0usize;
        parser.advance(&input, |event| match event {
            Event::Unicode(wide) => chars += wide.len(),
            Event::Print('\u{fffd}') => errors += 1,
            other => panic!("unexpected event {other:?}"),
        });
        assert_eq!(chars, 50_000);
        assert_eq!(errors, 1);
    }

    #[test]
    fn unicode_fast_path_handles_mixed_scalars_chunks_and_fallbacks() {
        let sample = "é\u{301}…🙂🚀";
        let mut chars = Vec::new();
        let mut events = 0;
        Parser::default().advance(sample.as_bytes(), |event| {
            let Event::Unicode(part) = event else {
                panic!("unexpected event {event:?}");
            };
            chars.extend_from_slice(part);
            events += 1;
        });
        assert_eq!(events, 1);
        assert_eq!(chars, sample.chars().collect::<Vec<_>>());

        let long = "é".repeat(WIDE_BATCH + 8);
        let mut lengths = Vec::new();
        Parser::default().advance(long.as_bytes(), |event| {
            let Event::Unicode(part) = event else {
                panic!("unexpected event {event:?}");
            };
            lengths.push(part.len());
        });
        assert_eq!(lengths, [WIDE_BATCH, 8]);

        let mut step = 0;
        Parser::default().advance("😀中文aé中".as_bytes(), |event| {
            match step {
                0 => assert!(matches!(
                    event,
                    Event::Unicode(chars) if chars == ['😀', '中', '文']
                )),
                1 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"a")),
                2 => assert!(matches!(event, Event::Unicode(chars) if chars == ['é', '中'])),
                _ => panic!("unexpected event {event:?}"),
            }
            step += 1;
        });
        assert_eq!(step, 3);

        let mut step = 0;
        Parser::default().advance(b"\xc3\xa9\xe0\x80\x80\xe2\x80\xa6", |event| {
            match step {
                0 => assert!(matches!(event, Event::Unicode(chars) if chars == ['é'])),
                1 => assert!(matches!(event, Event::Print('\u{fffd}'))),
                2 => assert!(matches!(event, Event::Unicode(chars) if chars == ['…'])),
                _ => panic!("unexpected event {event:?}"),
            }
            step += 1;
        });
        assert_eq!(step, 3);

        let mut parser = Parser::default();
        let mut step = 0;
        parser.advance(b"\xc3\xa9\xf0\x9f", |event| {
            match step {
                0 => assert!(matches!(event, Event::Unicode(chars) if chars == ['é'])),
                _ => panic!("unexpected event {event:?}"),
            }
            step += 1;
        });
        assert_eq!(step, 1);
        let mut seen = 0;
        parser.advance(b"\x99\x82", |event| {
            assert!(matches!(event, Event::Print('🙂')));
            seen += 1;
        });
        assert_eq!(seen, 1);

        let mut stream = Vec::new();
        stream.extend_from_slice("éñ\u{301}\u{302}…🙂🚀👨‍👩‍👧‍👦👍🏽🇺🇸".as_bytes());
        stream.extend_from_slice("e\u{301}\u{302}界\u{3099}\u{915}\u{93e}".as_bytes());
        stream.extend_from_slice(b"\xc3\xa9\xe0\x80\x80\xe2\x80\xa6\xf0\x9f");
        assert_chunked_consistent(&stream);
    }

    #[test]
    fn unicode_scalar_boundaries_and_rejections() {
        let sample = "\u{7ff}\u{800}\u{d7ff}\u{e000}\u{ffff}\u{10000}\u{10ffff}";
        let mut chars = Vec::new();
        let mut events = 0;
        Parser::default().advance(sample.as_bytes(), |event| {
            let Event::Unicode(part) = event else {
                panic!("unexpected event {event:?}");
            };
            chars.extend_from_slice(part);
            events += 1;
        });
        assert_eq!(events, 1);
        assert_eq!(chars, sample.chars().collect::<Vec<_>>());

        let cases: &[(&[u8], usize)] = &[
            (b"\xc0\x80", 2),
            (b"\xc1\xbf", 2),
            (b"\xed\xa0\x80", 1),
            (b"\xed\xbf\xbf", 1),
            (b"\xf0\x80\x80\x80", 1),
            (b"\xf0\x8f\xbf\xbf", 1),
            (b"\xf4\x90\x80\x80", 1),
            (b"\xf5\x80\x80\x80", 4),
        ];
        let mut rejected = Vec::new();
        for &(bytes, count) in cases {
            let mut parser = Parser::default();
            let mut errors = 0;
            parser.advance(bytes, |event| {
                assert!(matches!(event, Event::Print('\u{fffd}')), "case {bytes:?}");
                errors += 1;
            });
            assert_eq!(errors, count, "case {bytes:?}");
            rejected.extend_from_slice(bytes);
        }
        assert_chunked_consistent(&rejected);
    }

    #[test]
    fn wide_fast_path_batches_three_byte_wide_text() {
        let sample = "中文，。！？「」【】あア한Ａ";
        let mut chars = Vec::new();
        let mut events = 0;
        Parser::default().advance(sample.as_bytes(), |event| {
            let Event::Wide(wide) = event else {
                panic!("unexpected event {event:?}");
            };
            chars.extend_from_slice(wide);
            events += 1;
        });
        assert_eq!(events, 1);
        assert_eq!(chars, sample.chars().collect::<Vec<_>>());

        let long = "中".repeat(WIDE_BATCH + 8);
        let mut lengths = Vec::new();
        Parser::default().advance(long.as_bytes(), |event| {
            let Event::Wide(wide) = event else {
                panic!("unexpected event {event:?}");
            };
            lengths.push(wide.len());
        });
        assert_eq!(lengths, [WIDE_BATCH, 8]);

        let mut step = 0;
        Parser::default().advance("a中b文c😀d".as_bytes(), |event| {
            match step {
                0 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"a")),
                1 => assert!(matches!(event, Event::Wide(chars) if chars == ['中'])),
                2 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"b")),
                3 => assert!(matches!(event, Event::Wide(chars) if chars == ['文'])),
                4 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"c")),
                5 => assert!(matches!(event, Event::Unicode(chars) if chars == ['😀'])),
                6 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"d")),
                _ => panic!("unexpected event {event:?}"),
            }
            step += 1;
        });
        assert_eq!(step, 7);

        let mut step = 0;
        Parser::default().advance(b"\xe4\xb8\xad\xe0\x80\x80\xe6\x96\x87", |event| {
            match step {
                0 => assert!(matches!(event, Event::Wide(chars) if chars == ['中'])),
                1 => assert!(matches!(event, Event::Print('\u{fffd}'))),
                2 => assert!(matches!(event, Event::Wide(chars) if chars == ['文'])),
                _ => panic!("unexpected event {event:?}"),
            }
            step += 1;
        });
        assert_eq!(step, 3);

        let mut seen = 0;
        Parser::default().advance("…".as_bytes(), |event| {
            assert!(matches!(event, Event::Unicode(chars) if chars == ['…']));
            seen += 1;
        });
        assert_eq!(seen, 1);

        let mut parser = Parser::default();
        parser.advance(b"\xe4\xb8", |event| panic!("unexpected event {event:?}"));
        parser.advance(b"\xad", |event| {
            assert!(matches!(event, Event::Print('中')));
        });
        let mut seen = 0;
        parser.advance(b"\xe6\x96\x87", |event| {
            assert!(matches!(event, Event::Wide(chars) if chars == ['文']));
            seen += 1;
        });
        assert_eq!(seen, 1);
    }

    #[test]
    fn ascii_line_merges_complete_printable_runs_only() {
        let mut parser = Parser::default();
        let mut line = None;
        let mut rest = 0;
        parser.advance(b"ab\r\ncd", |event| match event {
            Event::AsciiLine(bytes) => line = Some(bytes.to_vec()),
            Event::Ascii(bytes) => rest += bytes.len(),
            other => panic!("unexpected event {other:?}"),
        });
        assert_eq!(line.as_deref(), Some(b"ab".as_slice()));
        assert_eq!(rest, 2);

        let mut parser = Parser::default();
        let mut lines = 0;
        let mut controls = Vec::new();
        let chunks: [&[u8]; 3] = [b"ab\r", b"\n", b"\r\n"];
        for chunk in chunks {
            parser.advance(chunk, |event| match event {
                Event::AsciiLine(_) => lines += 1,
                Event::Ascii(_) => {}
                Event::Control(byte) => controls.push(byte),
                other => panic!("unexpected event {other:?}"),
            });
        }
        assert_eq!(lines, 0);
        assert_eq!(controls, [b'\r', b'\n', b'\r', b'\n']);

        assert_chunked_consistent(
            b"ab\r\ncd\r\n\x07x\r\n\x1b[31my\r\n\xe4\xb8\xad\r\n\x1b[1\r\n;2m",
        );
    }

    #[test]
    fn ascii_line_blocks_emit_complete_lines_and_fallbacks() {
        let mut step = 0;
        Parser::default().advance(b"one\r\ntwo\r\nthree\r\nx", |event| {
            match step {
                0 => assert!(matches!(event, Event::AsciiLine(bytes) if bytes == b"one")),
                1 => assert!(matches!(event, Event::AsciiLine(bytes) if bytes == b"two")),
                2 => assert!(matches!(event, Event::AsciiLine(bytes) if bytes == b"three")),
                3 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"x")),
                _ => panic!("unexpected event {event:?}"),
            }
            step += 1;
        });
        assert_eq!(step, 4);

        let mut step = 0;
        Parser::default().advance(b"one\r\n\r\ntwo\r\n", |event| {
            match step {
                0 => assert!(matches!(event, Event::AsciiLine(bytes) if bytes == b"one")),
                1 => assert!(matches!(event, Event::Control(b'\r'))),
                2 => assert!(matches!(event, Event::Control(b'\n'))),
                3 => assert!(matches!(event, Event::AsciiLine(bytes) if bytes == b"two")),
                _ => panic!("unexpected event {event:?}"),
            }
            step += 1;
        });
        assert_eq!(step, 4);

        let mut step = 0;
        Parser::default().advance(b"head\r\nbody\x07tail\r\n", |event| {
            match step {
                0 => assert!(matches!(event, Event::AsciiLine(bytes) if bytes == b"head")),
                1 => assert!(matches!(event, Event::Ascii(bytes) if bytes == b"body")),
                2 => assert!(matches!(event, Event::Control(7))),
                3 => assert!(matches!(event, Event::AsciiLine(bytes) if bytes == b"tail")),
                _ => panic!("unexpected event {event:?}"),
            }
            step += 1;
        });
        assert_eq!(step, 4);
    }

    #[test]
    fn ascii_line_blocks_match_chunks_and_bytewise() {
        let mut stream = Vec::new();
        stream.extend_from_slice(b"one\r\ntwo\r\nthree\r\n");
        stream.extend_from_slice(b"\r\nafter-empty\r\n");
        stream.extend_from_slice(b"del\x7fcontinued\r\n");
        stream.extend_from_slice(b"before-esc\x1b[31mred\x1b[0m\r\n");
        stream.extend_from_slice(b"before-can\x18after-sub\x1aafter-crlf\r\n");
        stream.extend_from_slice("before-unicode\r\n中文🙂\r\n".as_bytes());
        stream.extend_from_slice(b"tail-without-crlf");
        assert_chunked_consistent(&stream);

        let mut long_fallback = b"head\r\n".to_vec();
        long_fallback.extend_from_slice(&[b'A'; 300]);
        long_fallback.extend_from_slice(b"\x1b[6n");
        assert_chunked_consistent(&long_fallback);

        let chunks: [&[u8]; 5] = [
            b"first\r\nsecond\r",
            b"\nthird\r",
            b"\n",
            b"\xf0\x9f",
            b"\x99\x82tail\r\n",
        ];
        let mut whole = Vec::new();
        for chunk in chunks {
            whole.extend_from_slice(chunk);
        }
        assert_eq!(
            feed_all(&mut Parser::default(), &chunks),
            feed(&mut Parser::default(), &whole)
        );
    }
}
