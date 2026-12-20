//! VT byte stream parser.
//!
//! The parser is independent of any terminal implementation and can be fed
//! arbitrary PTY read chunks. Events borrow parser or input storage only for
//! the duration of the `emit` call.

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const C1_ST: u8 = 0x9c;
const CSI_LIMIT: usize = 512;
const OSC_LIMIT: usize = 8192;
const APC_LIMIT: usize = 8 * 1024 * 1024;
const REQUEST_LIMIT: usize = 32;
const BUFFER_RETAIN_LIMIT: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event<'a> {
    Print(char),
    Ascii(&'a [u8]),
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
                                self.capture(&bytes[start..end], OSC_LIMIT);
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
                        let rest = &bytes[i..];
                        let len = rest
                            .iter()
                            .position(|&c| !(0x20..=0x7e).contains(&c))
                            .unwrap_or(rest.len());
                        emit(Event::Ascii(&rest[..len]));
                        i += len;
                    } else if self.have == 0 {
                        match utf8_len(b) {
                            Some(need) => {
                                self.utf8[0] = b;
                                self.have = 1;
                                self.need = need;
                                i += 1;
                            }
                            None => {
                                emit(Event::Print('\u{fffd}'));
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
        stream.extend_from_slice("中文测试🙂".as_bytes());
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
                    3 => assert!(matches!(event, Event::Print('中'))),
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
}
