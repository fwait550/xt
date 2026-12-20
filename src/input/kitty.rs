//! Kitty progressive keyboard protocol encoding.
//!
//! winit 0.30 does not expose CapsLock/NumLock lock state or the default
//! layout group, so Kitty lock modifier bits and base-layout alternate key
//! codes cannot be produced from public winit APIs.

use winit::event::{ElementState, KeyEvent};
use winit::keyboard::{Key, KeyCode, KeyLocation, ModifiersState, NamedKey, PhysicalKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

pub(super) const DISAMBIGUATE: u8 = 1;
pub(super) const EVENTS: u8 = 2;
pub(super) const ALTERNATE: u8 = 4;
pub(super) const ALL: u8 = 8;
pub(super) const ASSOCIATED: u8 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Press = 1,
    Repeat = 2,
    Release = 3,
}

pub(super) struct Event<'a> {
    pub key: &'a Key,
    pub unshifted: Key,
    pub physical: PhysicalKey,
    pub location: KeyLocation,
    pub kind: Kind,
    pub mods: ModifiersState,
    pub shift_consumed: bool,
    pub text: Option<&'a str>,
}

impl<'a> Event<'a> {
    pub(super) fn from_winit(event: &'a KeyEvent, mods: ModifiersState) -> Self {
        let unshifted = event.key_without_modifiers();
        // winit exposes no consumed-modifier API; approximate XKB shift_consumed.
        let shift_consumed =
            mods.shift_key() && codepoint(&event.logical_key) != codepoint(&unshifted);
        let kind = if event.state == ElementState::Released {
            Kind::Release
        } else if event.repeat {
            Kind::Repeat
        } else {
            Kind::Press
        };
        Self {
            key: &event.logical_key,
            unshifted,
            physical: event.physical_key,
            location: event.location,
            kind,
            mods,
            shift_consumed,
            text: event.text.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct FunctionalKey {
    number: u32,
    final_byte: u8,
    modifier: u8,
    modifier_only: bool,
}

impl FunctionalKey {
    fn new(number: u32) -> Self {
        Self {
            number,
            final_byte: b'u',
            modifier: 0,
            modifier_only: false,
        }
    }

    fn with_final(number: u32, final_byte: u8) -> Self {
        Self {
            number,
            final_byte,
            modifier: 0,
            modifier_only: false,
        }
    }

    fn modifier_only(number: u32) -> Self {
        Self {
            number,
            final_byte: b'u',
            modifier: 0,
            modifier_only: true,
        }
    }
}

pub(super) fn encode(event: &Event<'_>, flags: u8) -> Vec<u8> {
    let release = event.kind == Kind::Release;
    let mods = modifier_bits(event.mods);
    let special = functional(event);
    let cp = codepoint(event.key);
    let text = printable(cp) && (mods == 0 || (mods == 1 && event.shift_consumed));

    if flags & ALL == 0 {
        if mods == 0
            && let Some(bytes) = shortcut_bytes(event)
        {
            return if release { Vec::new() } else { bytes.to_vec() };
        }
        if text && !release {
            if let Some(text) = event.text.filter(|text| !text.is_empty()) {
                return text.as_bytes().to_vec();
            }
            if let Key::Character(chars) = event.key {
                return chars.as_bytes().to_vec();
            }
            let Some(ch) = char::from_u32(cp) else {
                return Vec::new();
            };
            let mut buf = [0u8; 4];
            return ch.encode_utf8(&mut buf).as_bytes().to_vec();
        }
    }

    let unshifted = codepoint(&event.unshifted);
    let key = special
        .unwrap_or_else(|| FunctionalKey::new(if printable(unshifted) { unshifted } else { cp }));
    if key.number == 0 || (key.modifier_only && flags & ALL == 0) {
        return Vec::new();
    }

    let m = 1 + u32::from(mods | key.modifier);
    let report_event = flags & EVENTS != 0 && event.kind != Kind::Press;
    let report_mods = m != 1 || report_event;
    let associated = flags & ASSOCIATED != 0 && text && !release;

    let mut out = String::with_capacity(32);
    out.push_str("\x1b[");
    if key.final_byte == b'u' || key.final_byte == b'~' || report_mods {
        push_num(&mut out, key.number);
    }
    if flags & ALTERNATE != 0 && special.is_none() {
        let shifted = printable(cp) && cp != key.number;
        if shifted {
            out.push(':');
            push_num(&mut out, cp);
        }
    }
    if report_mods {
        out.push(';');
        push_num(&mut out, m);
    }
    if report_event {
        out.push(':');
        push_num(&mut out, event.kind as u32);
    }
    if associated {
        if !report_mods {
            out.push(';');
        }
        out.push(';');
        push_num(&mut out, cp);
    }
    out.push(char::from(key.final_byte));
    out.into_bytes()
}

fn shortcut_bytes(event: &Event<'_>) -> Option<&'static [u8]> {
    if is_keypad(event) {
        return None;
    }
    match event.key {
        Key::Named(NamedKey::Enter) => Some(b"\r"),
        Key::Named(NamedKey::Tab) => Some(b"\t"),
        Key::Named(NamedKey::Backspace) => Some(b"\x7f"),
        _ => None,
    }
}

fn is_keypad(event: &Event<'_>) -> bool {
    event.location == KeyLocation::Numpad || is_numpad_physical(event.physical)
}

fn is_numpad_physical(physical: PhysicalKey) -> bool {
    matches!(
        physical,
        PhysicalKey::Code(
            KeyCode::Numpad0
                | KeyCode::Numpad1
                | KeyCode::Numpad2
                | KeyCode::Numpad3
                | KeyCode::Numpad4
                | KeyCode::Numpad5
                | KeyCode::Numpad6
                | KeyCode::Numpad7
                | KeyCode::Numpad8
                | KeyCode::Numpad9
                | KeyCode::NumpadAdd
                | KeyCode::NumpadBackspace
                | KeyCode::NumpadClear
                | KeyCode::NumpadClearEntry
                | KeyCode::NumpadComma
                | KeyCode::NumpadDecimal
                | KeyCode::NumpadDivide
                | KeyCode::NumpadEnter
                | KeyCode::NumpadEqual
                | KeyCode::NumpadHash
                | KeyCode::NumpadMemoryAdd
                | KeyCode::NumpadMemoryClear
                | KeyCode::NumpadMemoryRecall
                | KeyCode::NumpadMemoryStore
                | KeyCode::NumpadMemorySubtract
                | KeyCode::NumpadMultiply
                | KeyCode::NumpadParenLeft
                | KeyCode::NumpadParenRight
                | KeyCode::NumpadStar
                | KeyCode::NumpadSubtract
        )
    )
}

fn keypad_functional(event: &Event<'_>) -> Option<FunctionalKey> {
    if !is_keypad(event) {
        return None;
    }
    match event.key {
        Key::Named(named) => {
            let code = match named {
                NamedKey::Enter => 57414,
                NamedKey::ArrowLeft => 57417,
                NamedKey::ArrowRight => 57418,
                NamedKey::ArrowUp => 57419,
                NamedKey::ArrowDown => 57420,
                NamedKey::PageUp => 57421,
                NamedKey::PageDown => 57422,
                NamedKey::Home => 57423,
                NamedKey::End => 57424,
                NamedKey::Insert => 57425,
                NamedKey::Delete => 57426,
                NamedKey::Clear => 57427,
                _ => return None,
            };
            Some(FunctionalKey::new(code))
        }
        Key::Character(chars) => keypad_physical_code(event.physical)
            .or_else(|| keypad_char_code(chars.as_str()))
            .map(FunctionalKey::new),
        Key::Unidentified(_)
            if matches!(
                event.physical,
                PhysicalKey::Code(KeyCode::Numpad5 | KeyCode::NumpadClear)
            ) =>
        {
            Some(FunctionalKey::new(57427))
        }
        _ => None,
    }
}

fn keypad_physical_code(physical: PhysicalKey) -> Option<u32> {
    let PhysicalKey::Code(code) = physical else {
        return None;
    };
    Some(match code {
        KeyCode::Numpad0 => 57399,
        KeyCode::Numpad1 => 57400,
        KeyCode::Numpad2 => 57401,
        KeyCode::Numpad3 => 57402,
        KeyCode::Numpad4 => 57403,
        KeyCode::Numpad5 => 57404,
        KeyCode::Numpad6 => 57405,
        KeyCode::Numpad7 => 57406,
        KeyCode::Numpad8 => 57407,
        KeyCode::Numpad9 => 57408,
        KeyCode::NumpadDecimal => 57409,
        KeyCode::NumpadDivide => 57410,
        KeyCode::NumpadMultiply | KeyCode::NumpadStar => 57411,
        KeyCode::NumpadSubtract => 57412,
        KeyCode::NumpadAdd => 57413,
        KeyCode::NumpadEnter => 57414,
        KeyCode::NumpadEqual => 57415,
        KeyCode::NumpadComma => 57416,
        _ => return None,
    })
}

fn keypad_char_code(chars: &str) -> Option<u32> {
    Some(match chars {
        "0" => 57399,
        "1" => 57400,
        "2" => 57401,
        "3" => 57402,
        "4" => 57403,
        "5" => 57404,
        "6" => 57405,
        "7" => 57406,
        "8" => 57407,
        "9" => 57408,
        "." => 57409,
        "/" => 57410,
        "*" => 57411,
        "-" => 57412,
        "+" => 57413,
        "=" => 57415,
        "," => 57416,
        _ => return None,
    })
}

fn functional(event: &Event<'_>) -> Option<FunctionalKey> {
    if let Some(key) = keypad_functional(event) {
        return Some(key);
    }
    let Key::Named(named) = event.key else {
        return None;
    };
    Some(match named {
        NamedKey::Escape => FunctionalKey::new(27),
        NamedKey::Enter => FunctionalKey::new(13),
        NamedKey::Tab => FunctionalKey::new(9),
        NamedKey::Backspace => FunctionalKey::new(127),
        NamedKey::F3 => FunctionalKey::with_final(13, b'~'),
        NamedKey::F13 => FunctionalKey::new(57376),
        NamedKey::F14 => FunctionalKey::new(57377),
        NamedKey::F15 => FunctionalKey::new(57378),
        NamedKey::F16 => FunctionalKey::new(57379),
        NamedKey::F17 => FunctionalKey::new(57380),
        NamedKey::F18 => FunctionalKey::new(57381),
        NamedKey::F19 => FunctionalKey::new(57382),
        NamedKey::F20 => FunctionalKey::new(57383),
        NamedKey::F21 => FunctionalKey::new(57384),
        NamedKey::F22 => FunctionalKey::new(57385),
        NamedKey::F23 => FunctionalKey::new(57386),
        NamedKey::F24 => FunctionalKey::new(57387),
        NamedKey::F25 => FunctionalKey::new(57388),
        NamedKey::F26 => FunctionalKey::new(57389),
        NamedKey::F27 => FunctionalKey::new(57390),
        NamedKey::F28 => FunctionalKey::new(57391),
        NamedKey::F29 => FunctionalKey::new(57392),
        NamedKey::F30 => FunctionalKey::new(57393),
        NamedKey::F31 => FunctionalKey::new(57394),
        NamedKey::F32 => FunctionalKey::new(57395),
        NamedKey::F33 => FunctionalKey::new(57396),
        NamedKey::F34 => FunctionalKey::new(57397),
        NamedKey::F35 => FunctionalKey::new(57398),
        NamedKey::CapsLock => FunctionalKey::modifier_only(57358),
        NamedKey::ScrollLock => FunctionalKey::new(57359),
        NamedKey::NumLock => FunctionalKey::modifier_only(57360),
        NamedKey::PrintScreen | NamedKey::Print => FunctionalKey::new(57361),
        NamedKey::Pause => FunctionalKey::new(57362),
        NamedKey::ContextMenu => FunctionalKey::new(57363),
        NamedKey::MediaPlay => FunctionalKey::new(57428),
        NamedKey::MediaPause => FunctionalKey::new(57429),
        NamedKey::MediaStop => FunctionalKey::new(57432),
        NamedKey::MediaFastForward => FunctionalKey::new(57433),
        NamedKey::MediaRewind => FunctionalKey::new(57434),
        NamedKey::MediaTrackNext => FunctionalKey::new(57435),
        NamedKey::MediaTrackPrevious => FunctionalKey::new(57436),
        NamedKey::MediaRecord => FunctionalKey::new(57437),
        NamedKey::AudioVolumeDown => FunctionalKey::new(57438),
        NamedKey::AudioVolumeUp => FunctionalKey::new(57439),
        NamedKey::AudioVolumeMute => FunctionalKey::new(57440),
        NamedKey::Shift => modifier_key(
            event,
            57441,
            57447,
            1,
            Some(KeyCode::ShiftLeft),
            Some(KeyCode::ShiftRight),
        ),
        NamedKey::Control => modifier_key(
            event,
            57442,
            57448,
            4,
            Some(KeyCode::ControlLeft),
            Some(KeyCode::ControlRight),
        ),
        NamedKey::Alt => modifier_key(
            event,
            57443,
            57449,
            2,
            Some(KeyCode::AltLeft),
            Some(KeyCode::AltRight),
        ),
        NamedKey::Super => modifier_key(
            event,
            57444,
            57450,
            8,
            Some(KeyCode::SuperLeft),
            Some(KeyCode::SuperRight),
        ),
        NamedKey::Hyper => modifier_key(event, 57445, 57451, 16, None, None),
        NamedKey::Meta => modifier_key(event, 57446, 57452, 32, None, None),
        NamedKey::AltGraph => FunctionalKey::modifier_only(57453),
        NamedKey::ArrowUp => FunctionalKey::with_final(1, b'A'),
        NamedKey::ArrowDown => FunctionalKey::with_final(1, b'B'),
        NamedKey::ArrowRight => FunctionalKey::with_final(1, b'C'),
        NamedKey::ArrowLeft => FunctionalKey::with_final(1, b'D'),
        NamedKey::Home => FunctionalKey::with_final(1, b'H'),
        NamedKey::End => FunctionalKey::with_final(1, b'F'),
        NamedKey::Insert => FunctionalKey::with_final(2, b'~'),
        NamedKey::Delete => FunctionalKey::with_final(3, b'~'),
        NamedKey::PageUp => FunctionalKey::with_final(5, b'~'),
        NamedKey::PageDown => FunctionalKey::with_final(6, b'~'),
        NamedKey::F1 => FunctionalKey::with_final(1, b'P'),
        NamedKey::F2 => FunctionalKey::with_final(1, b'Q'),
        NamedKey::F4 => FunctionalKey::with_final(1, b'S'),
        NamedKey::F5 => FunctionalKey::with_final(15, b'~'),
        NamedKey::F6 => FunctionalKey::with_final(17, b'~'),
        NamedKey::F7 => FunctionalKey::with_final(18, b'~'),
        NamedKey::F8 => FunctionalKey::with_final(19, b'~'),
        NamedKey::F9 => FunctionalKey::with_final(20, b'~'),
        NamedKey::F10 => FunctionalKey::with_final(21, b'~'),
        NamedKey::F11 => FunctionalKey::with_final(23, b'~'),
        NamedKey::F12 => FunctionalKey::with_final(24, b'~'),
        _ => return None,
    })
}

fn modifier_key(
    event: &Event<'_>,
    left: u32,
    right: u32,
    modifier: u8,
    left_code: Option<KeyCode>,
    right_code: Option<KeyCode>,
) -> FunctionalKey {
    let right_side = match event.location {
        KeyLocation::Left => false,
        KeyLocation::Right => true,
        _ => match event.physical {
            PhysicalKey::Code(code) if Some(code) == right_code => true,
            PhysicalKey::Code(code) if Some(code) == left_code => false,
            _ => false,
        },
    };
    FunctionalKey {
        number: if right_side { right } else { left },
        final_byte: b'u',
        modifier,
        modifier_only: true,
    }
}

fn modifier_bits(mods: ModifiersState) -> u8 {
    let mut bits = 0;
    if mods.shift_key() {
        bits |= 1;
    }
    if mods.alt_key() {
        bits |= 2;
    }
    if mods.control_key() {
        bits |= 4;
    }
    if mods.super_key() {
        bits |= 8;
    }
    bits
}

fn codepoint(key: &Key) -> u32 {
    match key {
        Key::Character(chars) => chars.chars().next().map(u32::from).unwrap_or(0),
        Key::Named(NamedKey::Space) => 32,
        Key::Named(NamedKey::Enter) => 13,
        Key::Named(NamedKey::Tab) => 9,
        Key::Named(NamedKey::Backspace) => 8,
        Key::Named(NamedKey::Escape) => 27,
        Key::Named(NamedKey::Delete) => 127,
        _ => 0,
    }
}

fn printable(cp: u32) -> bool {
    (32..127).contains(&cp) || (160..=0x10ffff).contains(&cp)
}

fn push_num(out: &mut String, value: u32) {
    out.push_str(&value.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::keyboard::NativeKeyCode;

    const SHIFT: ModifiersState = ModifiersState::SHIFT;
    const CTRL: ModifiersState = ModifiersState::CONTROL;

    fn character(text: &str) -> Key {
        Key::Character(text.into())
    }

    fn named(key: NamedKey) -> Key {
        Key::Named(key)
    }

    fn event<'a>(key: &'a Key, mods: ModifiersState) -> Event<'a> {
        Event {
            key,
            unshifted: Key::Dead(None),
            physical: PhysicalKey::Unidentified(NativeKeyCode::Unidentified),
            location: KeyLocation::Standard,
            kind: Kind::Press,
            mods,
            shift_consumed: true,
            text: None,
        }
    }

    fn run(key: &Key, mods: ModifiersState, flags: u8) -> Vec<u8> {
        encode(&event(key, mods), flags)
    }

    fn check(actual: Vec<u8>, expected: &str) {
        assert_eq!(actual.as_slice(), expected.as_bytes());
    }

    #[test]
    fn plain_text_is_preserved() {
        let none = ModifiersState::empty();
        let flags = DISAMBIGUATE;
        for (key, expected) in [
            (character("a"), "a"),
            (character("é"), "é"),
            (character("你"), "你"),
        ] {
            check(run(&key, none, flags), expected);
        }

        let upper = character("A");
        let mut e = event(&upper, ModifiersState::SHIFT);
        e.unshifted = character("a");
        check(encode(&e, flags), "A");

        let bang = character("!");
        let mut e = event(&bang, ModifiersState::SHIFT);
        e.unshifted = character("1");
        check(encode(&e, flags), "!");

        let space = named(NamedKey::Space);
        let mut e = event(&space, ModifiersState::SHIFT);
        e.unshifted = space.clone();
        e.shift_consumed = false;
        check(encode(&e, flags), "\x1b[32;2u");

        let a = character("a");
        let mut e = event(&a, none);
        e.kind = Kind::Repeat;
        check(encode(&e, flags | EVENTS), "a");
        e.kind = Kind::Release;
        check(encode(&e, flags | EVENTS), "\x1b[97;1:3u");

        check(run(&a, none, ALL), "\x1b[97u");
    }

    #[test]
    fn disambiguates_special_and_modified_keys() {
        let none = ModifiersState::empty();
        let flags = DISAMBIGUATE;

        check(run(&named(NamedKey::Enter), none, flags), "\r");
        check(run(&named(NamedKey::Tab), none, flags), "\t");
        check(run(&named(NamedKey::Backspace), none, flags), "\x7f");
        check(run(&named(NamedKey::Escape), none, flags), "\x1b[27u");
        check(run(&named(NamedKey::Enter), SHIFT, flags), "\x1b[13;2u");
        check(run(&named(NamedKey::Tab), SHIFT, flags), "\x1b[9;2u");
        check(run(&named(NamedKey::Backspace), CTRL, flags), "\x1b[127;5u");
        check(run(&named(NamedKey::Escape), CTRL, flags), "\x1b[27;5u");

        let a = character("a");
        let mut e = event(&a, CTRL);
        e.unshifted = a.clone();
        check(encode(&e, flags), "\x1b[97;5u");

        let zero = character("0");
        let mut e = event(&zero, CTRL);
        e.unshifted = zero.clone();
        e.location = KeyLocation::Numpad;
        e.physical = PhysicalKey::Code(KeyCode::Numpad0);
        check(encode(&e, flags), "\x1b[57399;5u");

        let keypad_enter = named(NamedKey::Enter);
        let mut e = event(&keypad_enter, none);
        e.location = KeyLocation::Numpad;
        e.physical = PhysicalKey::Code(KeyCode::NumpadEnter);
        check(encode(&e, flags), "\x1b[57414u");

        let keypad_tab = named(NamedKey::Tab);
        let mut e = event(&keypad_tab, none);
        e.location = KeyLocation::Numpad;
        check(encode(&e, flags), "\x1b[9u");
    }

    #[test]
    fn event_types_and_alternate_keys() {
        let none = ModifiersState::empty();
        let both = CTRL | SHIFT;
        let flags = DISAMBIGUATE | EVENTS | ALTERNATE;

        let p = character("P");
        let mut e = event(&p, both);
        e.unshifted = character("p");
        check(encode(&e, flags), "\x1b[112:80;6u");

        let m = character("M");
        let mut e = event(&m, both);
        e.unshifted = character("m");
        check(encode(&e, flags), "\x1b[109:77;6u");

        let cyr = character("ф");
        check(run(&cyr, CTRL, flags), "\x1b[1092;5u");

        check(run(&character("-"), CTRL, flags), "\x1b[45;5u");

        let enter = named(NamedKey::Enter);
        let mut e = event(&enter, SHIFT);
        e.kind = Kind::Repeat;
        check(encode(&e, DISAMBIGUATE | EVENTS), "\x1b[13;2:2u");
        e.kind = Kind::Release;
        check(encode(&e, DISAMBIGUATE | EVENTS), "\x1b[13;2:3u");
        let mut e = event(&enter, none);
        e.kind = Kind::Release;
        check(encode(&e, DISAMBIGUATE | EVENTS), "");

        let left = named(NamedKey::ArrowLeft);
        let mut e = event(&left, CTRL);
        e.kind = Kind::Repeat;
        check(encode(&e, flags), "\x1b[1;5:2D");
    }

    #[test]
    fn all_flag_modifiers_and_associated_text() {
        let none = ModifiersState::empty();
        let all = DISAMBIGUATE | EVENTS | ALTERNATE | ALL | ASSOCIATED;
        let a = character("a");

        check(run(&a, none, all), "\x1b[97;;97u");

        let upper = character("A");
        let mut e = event(&upper, ModifiersState::SHIFT);
        e.unshifted = character("a");
        check(encode(&e, all), "\x1b[97:65;2;65u");

        let mut e = event(&a, none);
        e.kind = Kind::Release;
        check(encode(&e, all), "\x1b[97;1:3u");

        let shift = named(NamedKey::Shift);
        let mut e = event(&shift, none);
        e.location = KeyLocation::Left;
        e.physical = PhysicalKey::Code(KeyCode::ShiftLeft);
        check(encode(&e, all), "\x1b[57441;2u");
        check(encode(&e, DISAMBIGUATE), "");

        let control = named(NamedKey::Control);
        let mut e = event(&control, none);
        e.location = KeyLocation::Right;
        e.physical = PhysicalKey::Code(KeyCode::ControlRight);
        check(encode(&e, all), "\x1b[57448;5u");

        check(run(&named(NamedKey::CapsLock), none, all), "\x1b[57358u");
    }

    #[test]
    fn function_and_navigation_keys() {
        let none = ModifiersState::empty();
        let flags = DISAMBIGUATE;
        for (key, expected) in [
            (named(NamedKey::ArrowUp), "\x1b[A"),
            (named(NamedKey::Home), "\x1b[H"),
            (named(NamedKey::Insert), "\x1b[2~"),
            (named(NamedKey::Delete), "\x1b[3~"),
            (named(NamedKey::PageUp), "\x1b[5~"),
            (named(NamedKey::PageDown), "\x1b[6~"),
            (named(NamedKey::F1), "\x1b[P"),
            (named(NamedKey::F2), "\x1b[Q"),
            (named(NamedKey::F3), "\x1b[13~"),
            (named(NamedKey::F4), "\x1b[S"),
            (named(NamedKey::F5), "\x1b[15~"),
            (named(NamedKey::F12), "\x1b[24~"),
            (named(NamedKey::F13), "\x1b[57376u"),
            (named(NamedKey::F35), "\x1b[57398u"),
            (named(NamedKey::MediaPlay), "\x1b[57428u"),
            (named(NamedKey::AudioVolumeMute), "\x1b[57440u"),
            (named(NamedKey::PrintScreen), "\x1b[57361u"),
            (named(NamedKey::Pause), "\x1b[57362u"),
            (named(NamedKey::ContextMenu), "\x1b[57363u"),
        ] {
            check(run(&key, none, flags), expected);
        }
        check(run(&named(NamedKey::F1), SHIFT, flags), "\x1b[1;2P");
        check(run(&named(NamedKey::F3), SHIFT, flags), "\x1b[13;2~");
    }

    #[test]
    fn keypad_functional_codes() {
        let none = ModifiersState::empty();
        let all = ALL;

        for (digit, code) in (0..=9).zip(57399..=57408) {
            let key = character(&digit.to_string());
            let mut e = event(&key, none);
            e.unshifted = key.clone();
            e.location = KeyLocation::Numpad;
            check(encode(&e, all), &format!("\x1b[{code}u"));
        }
        for (input, code) in [
            ("*", 57411),
            ("+", 57413),
            (",", 57416),
            ("-", 57412),
            (".", 57409),
            ("/", 57410),
            ("=", 57415),
        ] {
            let key = character(input);
            let mut e = event(&key, none);
            e.unshifted = key.clone();
            e.location = KeyLocation::Numpad;
            check(encode(&e, all), &format!("\x1b[{code}u"));
        }

        let keypad_enter = named(NamedKey::Enter);
        let mut e = event(&keypad_enter, none);
        e.location = KeyLocation::Numpad;
        check(encode(&e, all), "\x1b[57414u");

        for (key, code) in [
            (NamedKey::ArrowLeft, 57417),
            (NamedKey::ArrowRight, 57418),
            (NamedKey::ArrowUp, 57419),
            (NamedKey::ArrowDown, 57420),
            (NamedKey::PageUp, 57421),
            (NamedKey::PageDown, 57422),
            (NamedKey::Home, 57423),
            (NamedKey::End, 57424),
            (NamedKey::Insert, 57425),
            (NamedKey::Delete, 57426),
            (NamedKey::Clear, 57427),
        ] {
            let key = named(key);
            let mut e = event(&key, none);
            e.location = KeyLocation::Numpad;
            check(encode(&e, all), &format!("\x1b[{code}u"));
        }

        let begin = Key::Unidentified(winit::keyboard::NativeKey::Unidentified);
        let mut e = event(&begin, none);
        e.location = KeyLocation::Numpad;
        e.physical = PhysicalKey::Code(KeyCode::Numpad5);
        check(encode(&e, all), "\x1b[57427u");

        let comma = character(",");
        let mut e = event(&comma, none);
        e.unshifted = comma.clone();
        e.location = KeyLocation::Numpad;
        e.physical = PhysicalKey::Code(KeyCode::NumpadDecimal);
        check(encode(&e, all), "\x1b[57409u");

        let zero = character("0");
        let mut e = event(&zero, none);
        e.unshifted = zero.clone();
        e.location = KeyLocation::Numpad;
        e.physical = PhysicalKey::Code(KeyCode::Numpad0);
        check(encode(&e, DISAMBIGUATE), "0");

        let mut e = event(&zero, none);
        e.unshifted = zero.clone();
        check(encode(&e, all), "\x1b[48u");
    }
}
