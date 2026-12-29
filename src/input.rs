//! Keyboard and clipboard encoding for the terminal PTY.

mod kitty;

use crate::model::TermMode;
use winit::event::KeyEvent;
use winit::keyboard::{Key, KeyCode, KeyLocation, ModifiersState, NamedKey, PhysicalKey};

const ESC: u8 = 0x1b;
/// Maximum raw text size accepted for one explicit paste.
pub(crate) const MAX_PASTE_BYTES: usize = 8 * 1024 * 1024;
/// Bounded input deferred while an asynchronous paste request is pending.
pub(crate) const MAX_DEFERRED_INPUT_ENTRIES: usize = 64;
pub(crate) const MAX_DEFERRED_INPUT_BYTES: usize = 64 * 1024;
/// Bracketed paste markers wrapped around encoded text.
const BRACKETED_PASTE_OPEN: &[u8] = b"\x1b[200~";
const BRACKETED_PASTE_CLOSE: &[u8] = b"\x1b[201~";
pub(crate) const BRACKETED_PASTE_MARKER_BYTES: usize =
    BRACKETED_PASTE_OPEN.len() + BRACKETED_PASTE_CLOSE.len();

/// Kitty can report these keys on their own, even before a shortcut is complete.
pub(crate) fn is_modifier_key(key: &Key) -> bool {
    matches!(
        key,
        Key::Named(
            NamedKey::Shift
                | NamedKey::Control
                | NamedKey::Alt
                | NamedKey::AltGraph
                | NamedKey::Super
                | NamedKey::Hyper
                | NamedKey::Meta
                | NamedKey::CapsLock
                | NamedKey::NumLock
        )
    )
}

/// Return the ASCII key for a Ctrl-modified non-ASCII logical character on a
/// physical `KeyA..KeyZ`, used by legacy Ctrl encoding and shortcut matching.
/// ASCII layouts (including Dvorak), AltGr/Ctrl+Alt, Super, IME/Dead keys and
/// unmapped physical keys are left unchanged.
pub(crate) fn ctrl_ascii_fallback(
    key: &Key,
    physical: PhysicalKey,
    mods: ModifiersState,
) -> Option<Key> {
    if !mods.control_key() || mods.alt_key() || mods.super_key() {
        return None;
    }
    let Key::Character(chars) = key else {
        return None;
    };
    let mut iter = chars.chars();
    let ch = iter.next()?;
    if iter.next().is_some() || ch.is_ascii() {
        return None;
    }
    let PhysicalKey::Code(code) = physical else {
        return None;
    };
    let letter = match code {
        KeyCode::KeyA => "a",
        KeyCode::KeyB => "b",
        KeyCode::KeyC => "c",
        KeyCode::KeyD => "d",
        KeyCode::KeyE => "e",
        KeyCode::KeyF => "f",
        KeyCode::KeyG => "g",
        KeyCode::KeyH => "h",
        KeyCode::KeyI => "i",
        KeyCode::KeyJ => "j",
        KeyCode::KeyK => "k",
        KeyCode::KeyL => "l",
        KeyCode::KeyM => "m",
        KeyCode::KeyN => "n",
        KeyCode::KeyO => "o",
        KeyCode::KeyP => "p",
        KeyCode::KeyQ => "q",
        KeyCode::KeyR => "r",
        KeyCode::KeyS => "s",
        KeyCode::KeyT => "t",
        KeyCode::KeyU => "u",
        KeyCode::KeyV => "v",
        KeyCode::KeyW => "w",
        KeyCode::KeyX => "x",
        KeyCode::KeyY => "y",
        KeyCode::KeyZ => "z",
        _ => return None,
    };
    Some(Key::Character(letter.into()))
}

/// Encode a key press or repeat event for the PTY in legacy mode.
///
/// `text` is the text produced by the key event, when available. Release
/// events, application shortcuts and IME events are handled by the caller.
pub fn encode(key: &Key, text: Option<&str>, mods: ModifiersState, mode: TermMode) -> Vec<u8> {
    encode_key_mode(key, text, mods, mode, 1)
}

/// Encode a winit key event using Kitty keyboard protocol flags or legacy mode.
///
/// `flags` bits: 1 disambiguate, 2 report events, 4 alternate keys, 8 report
/// all keys, 16 associated text. `modify_other_keys == 2` enables zoot's
/// modifyOtherKeys CSI 27 sequences in the legacy path.
///
/// winit does not expose CapsLock/NumLock lock state or the default layout
/// group, so Kitty lock modifier bits and base-layout alternate key codes are
/// not emitted.
pub fn encode_key(
    event: &KeyEvent,
    mods: ModifiersState,
    mode: TermMode,
    flags: u8,
    modify_other_keys: u8,
) -> Vec<u8> {
    let parts = kitty::Event::from_winit(event, mods);
    encode_key_parts(parts, mode, flags, modify_other_keys)
}

/// Encode the standard Ctrl+Shift+C copy shortcut as Kitty `CSI 99;6u` (and
/// its release event when the application requested event reporting).
/// Returns nothing when Kitty disambiguation is not enabled, so the shortcut
/// can never fall back to a plain `^C` control byte.
pub(crate) fn copy_shortcut(flags: u8, release: bool) -> Vec<u8> {
    if flags & kitty::DISAMBIGUATE == 0 {
        return Vec::new();
    }
    let key = Key::Character("c".into());
    let event = kitty::Event {
        key: &key,
        unshifted: key.clone(),
        physical: PhysicalKey::Code(KeyCode::KeyC),
        location: KeyLocation::Standard,
        kind: if release {
            kitty::Kind::Release
        } else {
            kitty::Kind::Press
        },
        mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
        shift_consumed: false,
        text: None,
    };
    encode_key_parts(event, TermMode::empty(), flags, 1)
}

fn encode_key_parts(
    event: kitty::Event<'_>,
    mode: TermMode,
    flags: u8,
    modify_other_keys: u8,
) -> Vec<u8> {
    let flags = flags & 0x1f;
    if event.kind == kitty::Kind::Release && flags & kitty::EVENTS == 0 {
        return Vec::new();
    }
    if flags & (kitty::ALL | kitty::DISAMBIGUATE) != 0
        || (flags & kitty::EVENTS != 0 && event.kind != kitty::Kind::Press)
    {
        return kitty::encode(&event, flags);
    }
    let fallback = if modify_other_keys != 2
        && flags & (kitty::ALL | kitty::DISAMBIGUATE | kitty::EVENTS) == 0
    {
        ctrl_ascii_fallback(event.key, event.physical, event.mods)
    } else {
        None
    };
    legacy_event_parts(
        fallback.as_ref().unwrap_or(event.key),
        event.text,
        event.location,
        event.mods,
        mode,
        modify_other_keys,
    )
}

fn legacy_event_parts(
    key: &Key,
    text: Option<&str>,
    location: KeyLocation,
    mods: ModifiersState,
    mode: TermMode,
    modify_other_keys: u8,
) -> Vec<u8> {
    if mode.contains(TermMode::APP_KEYPAD)
        && location == KeyLocation::Numpad
        && let Some(code) = keypad_code(key)
    {
        return keypad_key(code, mods);
    }
    if modify_other_keys == 2 {
        encode_key_mode(key, text, mods, mode, 2)
    } else {
        encode(key, text, mods, mode)
    }
}

fn encode_key_mode(
    key: &Key,
    text: Option<&str>,
    mods: ModifiersState,
    mode: TermMode,
    modify_other_keys: u8,
) -> Vec<u8> {
    match key {
        Key::Named(named) => encode_named(*named, text, mods, mode, modify_other_keys),
        Key::Character(chars) => encode_character(chars.as_str(), text, mods, modify_other_keys),
        Key::Dead(_) | Key::Unidentified(_) => Vec::new(),
    }
}

/// Map a keypad key's logical key to its SS3 final byte (VT100 order `j..y`).
fn keypad_code(key: &Key) -> Option<u8> {
    match key {
        Key::Named(NamedKey::Enter) => Some(b'M'),
        Key::Character(chars) => match chars.as_str() {
            "*" => Some(b'j'),
            "+" => Some(b'k'),
            "," => Some(b'l'),
            "-" => Some(b'm'),
            "." => Some(b'n'),
            "/" => Some(b'o'),
            "0" => Some(b'p'),
            "1" => Some(b'q'),
            "2" => Some(b'r'),
            "3" => Some(b's'),
            "4" => Some(b't'),
            "5" => Some(b'u'),
            "6" => Some(b'v'),
            "7" => Some(b'w'),
            "8" => Some(b'x'),
            "9" => Some(b'y'),
            "=" => Some(b'X'),
            _ => None,
        },
        _ => None,
    }
}

fn keypad_key(code: u8, mods: ModifiersState) -> Vec<u8> {
    let modifier = modifier_code(mods);
    if modifier > 1 {
        format!("\x1bO{modifier}{}", char::from(code)).into_bytes()
    } else {
        vec![ESC, b'O', code]
    }
}

/// Encode pasted text, wrapping it in bracketed paste markers when enabled.
///
/// CRLF and lone CR/LF become `\n` in bracketed mode and `\r` otherwise. C0
/// controls other than tab and line breaks are dropped, as is DEL, so
/// clipboard contents cannot terminate a bracketed paste early. Newlines are
/// preserved, so a multi-line paste can still submit or execute commands in
/// the receiving application.
pub fn paste(text: &str, mode: TermMode) -> Vec<u8> {
    let bracketed = mode.contains(TermMode::BRACKETED_PASTE);
    let mut out = Vec::with_capacity(
        text.len()
            + if bracketed {
                BRACKETED_PASTE_MARKER_BYTES
            } else {
                0
            },
    );
    if bracketed {
        out.extend_from_slice(BRACKETED_PASTE_OPEN);
    }

    let bytes = text.as_bytes();
    for (i, &byte) in bytes.iter().enumerate() {
        // Drop the CR of a CRLF pair; the LF is normalized below.
        if byte == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            continue;
        }
        match byte {
            b'\r' | b'\n' => out.push(if bracketed { b'\n' } else { b'\r' }),
            b'\t' | 0x20..=0x7e | 0x80..=0xff => out.push(byte),
            _ => {}
        }
    }

    if bracketed {
        out.extend_from_slice(BRACKETED_PASTE_CLOSE);
    }
    out
}

fn encode_named(
    named: NamedKey,
    text: Option<&str>,
    mods: ModifiersState,
    mode: TermMode,
    modify_other_keys: u8,
) -> Vec<u8> {
    match named {
        NamedKey::Enter => {
            let bytes: &[u8] = if mode.contains(TermMode::LINE_FEED_NEW_LINE) {
                b"\r\n"
            } else {
                b"\r"
            };
            special_key(13, bytes, mods, modify_other_keys)
        }
        NamedKey::Tab => {
            let bytes: &[u8] = if mods.shift_key() { b"\x1b[Z" } else { b"\t" };
            special_key(9, bytes, mods, modify_other_keys)
        }
        NamedKey::Backspace => {
            let bytes: &[u8] = if mods.control_key() { b"\x08" } else { b"\x7f" };
            special_key(127, bytes, mods, modify_other_keys)
        }
        NamedKey::Escape => special_key(27, b"\x1b", mods, modify_other_keys),
        NamedKey::Space => encode_character(" ", text, mods, modify_other_keys),
        NamedKey::ArrowUp => cursor_key(b'A', mods, mode),
        NamedKey::ArrowDown => cursor_key(b'B', mods, mode),
        NamedKey::ArrowRight => cursor_key(b'C', mods, mode),
        NamedKey::ArrowLeft => cursor_key(b'D', mods, mode),
        NamedKey::Home => cursor_key(b'H', mods, mode),
        NamedKey::End => cursor_key(b'F', mods, mode),
        NamedKey::Insert => tilde_key(2, mods),
        NamedKey::Delete => tilde_key(3, mods),
        NamedKey::PageUp => tilde_key(5, mods),
        NamedKey::PageDown => tilde_key(6, mods),
        NamedKey::F1 => cursor_key(b'P', mods, mode),
        NamedKey::F2 => cursor_key(b'Q', mods, mode),
        NamedKey::F3 => cursor_key(b'R', mods, mode),
        NamedKey::F4 => cursor_key(b'S', mods, mode),
        NamedKey::F5 => tilde_key(15, mods),
        NamedKey::F6 => tilde_key(17, mods),
        NamedKey::F7 => tilde_key(18, mods),
        NamedKey::F8 => tilde_key(19, mods),
        NamedKey::F9 => tilde_key(20, mods),
        NamedKey::F10 => tilde_key(21, mods),
        NamedKey::F11 => tilde_key(23, mods),
        NamedKey::F12 => tilde_key(24, mods),
        _ => Vec::new(),
    }
}

fn encode_character(
    chars: &str,
    text: Option<&str>,
    mods: ModifiersState,
    modify_other_keys: u8,
) -> Vec<u8> {
    let code = modifier_code(mods);
    if mods.super_key() || (modify_other_keys == 2 && code > 1) {
        let Some(ch) = chars.chars().next() else {
            return Vec::new();
        };
        if code != 2 || ch.is_ascii_alphabetic() {
            return extended_csi(ch as u32, mods);
        }
    }
    if mods.control_key() {
        let Some(ch) = chars.chars().next() else {
            return Vec::new();
        };
        let mut buf = [0u8; 4];
        let encoded = control_code(ch).encode_utf8(&mut buf);
        with_alt(encoded.as_bytes(), mods)
    } else {
        let text = text.filter(|text| !text.is_empty()).unwrap_or(chars);
        with_alt(text.as_bytes(), mods)
    }
}

fn special_key(
    codepoint: u32,
    bytes: &[u8],
    mods: ModifiersState,
    modify_other_keys: u8,
) -> Vec<u8> {
    let code = modifier_code(mods);
    if mods.super_key() || (modify_other_keys == 2 && code > 1) {
        extended_csi(codepoint, mods)
    } else {
        with_alt(bytes, mods)
    }
}

fn extended_csi(codepoint: u32, mods: ModifiersState) -> Vec<u8> {
    if codepoint == 0 {
        return Vec::new();
    }
    format!("\x1b[27;{};{codepoint}~", modifier_code(mods)).into_bytes()
}

fn cursor_key(letter: u8, mods: ModifiersState, mode: TermMode) -> Vec<u8> {
    let modifier = modifier_code(mods);
    if modifier > 1 {
        return format!("\x1b[1;{modifier}{}", char::from(letter)).into_bytes();
    }
    // F1..F4 always use SS3; arrows and Home/End only in application mode.
    let introducer = if mode.contains(TermMode::APP_CURSOR) || matches!(letter, b'P'..=b'S') {
        b'O'
    } else {
        b'['
    };
    vec![ESC, introducer, letter]
}

fn tilde_key(number: u8, mods: ModifiersState) -> Vec<u8> {
    let modifier = modifier_code(mods);
    if modifier > 1 {
        format!("\x1b[{number};{modifier}~").into_bytes()
    } else {
        format!("\x1b[{number}~").into_bytes()
    }
}

fn modifier_code(mods: ModifiersState) -> u8 {
    let mut code = 1;
    if mods.shift_key() {
        code += 1;
    }
    if mods.alt_key() {
        code += 2;
    }
    if mods.control_key() {
        code += 4;
    }
    if mods.super_key() {
        code += 8;
    }
    code
}

fn with_alt(bytes: &[u8], mods: ModifiersState) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + usize::from(mods.alt_key()));
    if mods.alt_key() {
        out.push(ESC);
    }
    out.extend_from_slice(bytes);
    out
}

/// Map a character to its legacy Ctrl combination.
fn control_code(ch: char) -> char {
    match ch {
        ' ' | '2' | '@' | '`' => '\0',
        'A'..='_' | 'a'..='z' => char::from((ch as u8) & 0x1f),
        '3'..='7' => char::from((ch as u8 - b'3') + 27),
        '8' | '?' => '\x7f',
        '/' => '\x1f',
        _ => ch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::keyboard::{NativeKey, NativeKeyCode};

    const SHIFT: ModifiersState = ModifiersState::SHIFT;
    const CTRL: ModifiersState = ModifiersState::CONTROL;
    const ALT: ModifiersState = ModifiersState::ALT;
    const SUPER: ModifiersState = ModifiersState::SUPER;

    fn named(key: NamedKey) -> Key {
        Key::Named(key)
    }

    fn character(text: &str) -> Key {
        Key::Character(text.into())
    }

    fn encode_event_parts(
        key: &Key,
        text: Option<&str>,
        location: KeyLocation,
        mods: ModifiersState,
        mode: TermMode,
    ) -> Vec<u8> {
        legacy_event_parts(key, text, location, mods, mode, 1)
    }

    fn check_encoded(cases: &[(Key, Option<&str>, ModifiersState, &str)], mode: TermMode) {
        for (key, text, mods, expected) in cases {
            let actual = encode(key, *text, *mods, mode);
            assert_eq!(
                actual.as_slice(),
                expected.as_bytes(),
                "key={key:?}, text={text:?}, mods={mods:?}"
            );
        }
    }

    fn check_named(cases: &[(NamedKey, ModifiersState, TermMode, &str)]) {
        for (key, mods, mode, expected) in cases {
            let actual = encode(&named(*key), None, *mods, *mode);
            assert_eq!(
                actual.as_slice(),
                expected.as_bytes(),
                "key={key:?}, mods={mods:?}"
            );
        }
    }

    fn kitty_event<'a>(key: &'a Key, mods: ModifiersState, kind: kitty::Kind) -> kitty::Event<'a> {
        kitty::Event {
            key,
            unshifted: key.clone(),
            physical: PhysicalKey::Unidentified(NativeKeyCode::Unidentified),
            location: KeyLocation::Standard,
            kind,
            mods,
            shift_consumed: true,
            text: None,
        }
    }

    fn check_keypad(cases: &[(Key, ModifiersState, &str)]) {
        let mode = TermMode::APP_KEYPAD;
        for (key, mods, expected) in cases {
            let actual = encode_event_parts(key, None, KeyLocation::Numpad, *mods, mode);
            assert_eq!(
                actual.as_slice(),
                expected.as_bytes(),
                "key={key:?}, mods={mods:?}"
            );
        }
    }

    type EventCase<'a> = (
        Key,
        Option<&'a str>,
        KeyLocation,
        ModifiersState,
        TermMode,
        &'a str,
    );

    fn check_event(cases: &[EventCase<'_>]) {
        for (key, text, location, mods, mode, expected) in cases {
            let actual = encode_event_parts(key, *text, *location, *mods, *mode);
            assert_eq!(
                actual.as_slice(),
                expected.as_bytes(),
                "key={key:?}, location={location:?}, mods={mods:?}"
            );
        }
    }

    #[test]
    fn plain_text_unicode_and_alt() {
        let none = ModifiersState::empty();
        let mode = TermMode::empty();
        check_encoded(
            &[
                (character("a"), Some("a"), none, "a"),
                (character("a"), None, none, "a"),
                (character("é"), Some("é"), none, "é"),
                (character("a"), Some("´a"), none, "´a"),
                (character("!"), Some("!"), SHIFT, "!"),
                (character("a"), Some("a"), ALT, "\x1ba"),
                (character("é"), None, ALT, "\x1bé"),
                (named(NamedKey::Space), Some(" "), none, " "),
                (named(NamedKey::Space), None, none, " "),
                (named(NamedKey::Space), Some(" "), ALT, "\x1b "),
            ],
            mode,
        );
        for key in [
            Key::Dead(Some('´')),
            Key::Dead(None),
            Key::Unidentified(NativeKey::Unidentified),
        ] {
            assert!(encode(&key, None, none, mode).is_empty());
        }
    }

    #[test]
    fn ctrl_and_alt_combinations() {
        let mode = TermMode::empty();
        check_encoded(
            &[
                (character("c"), Some("c"), CTRL, "\x03"),
                (character("C"), Some("C"), CTRL | SHIFT, "\x03"),
                (character("a"), None, CTRL, "\x01"),
                (character("v"), Some("v"), CTRL, "\x16"),
                (character("z"), Some("z"), CTRL, "\x1a"),
                (character("2"), Some("2"), CTRL, "\0"),
                (character("@"), Some("@"), CTRL, "\0"),
                (character("`"), Some("`"), CTRL, "\0"),
                (named(NamedKey::Space), Some(" "), CTRL, "\0"),
                (character("3"), Some("3"), CTRL, "\x1b"),
                (character("4"), Some("4"), CTRL, "\x1c"),
                (character("7"), Some("7"), CTRL, "\x1f"),
                (character("8"), Some("8"), CTRL, "\x7f"),
                (character("?"), Some("?"), CTRL, "\x7f"),
                (character("/"), Some("/"), CTRL, "\x1f"),
                (character("["), Some("["), CTRL, "\x1b"),
                (character("\\"), Some("\\"), CTRL, "\x1c"),
                (character("]"), Some("]"), CTRL, "\x1d"),
                (character("^"), Some("^"), CTRL, "\x1e"),
                (character("_"), Some("_"), CTRL, "\x1f"),
                (character("1"), Some("1"), CTRL, "1"),
                (character("ф"), Some("ф"), CTRL, "ф"),
                (character("c"), Some("c"), CTRL | ALT, "\x1b\x03"),
                (character("c"), Some("c"), CTRL | ALT | SHIFT, "\x1b\x03"),
                (character("c"), Some("c"), ALT, "\x1bc"),
            ],
            mode,
        );
    }

    #[test]
    fn enter_tab_backspace_and_escape() {
        let none = ModifiersState::empty();
        let mode = TermMode::empty();
        check_encoded(
            &[
                (named(NamedKey::Enter), Some("\r"), none, "\r"),
                (named(NamedKey::Enter), None, SHIFT, "\r"),
                (named(NamedKey::Enter), None, CTRL, "\r"),
                (named(NamedKey::Enter), None, ALT, "\x1b\r"),
                (named(NamedKey::Tab), Some("\t"), none, "\t"),
                (named(NamedKey::Tab), None, SHIFT, "\x1b[Z"),
                (named(NamedKey::Tab), None, CTRL, "\t"),
                (named(NamedKey::Tab), None, ALT, "\x1b\t"),
                (named(NamedKey::Tab), None, ALT | SHIFT, "\x1b\x1b[Z"),
                (named(NamedKey::Backspace), None, none, "\x7f"),
                (named(NamedKey::Backspace), None, SHIFT, "\x7f"),
                (named(NamedKey::Backspace), None, CTRL, "\x08"),
                (named(NamedKey::Backspace), None, ALT, "\x1b\x7f"),
                (named(NamedKey::Backspace), None, CTRL | ALT, "\x1b\x08"),
                (named(NamedKey::Escape), Some("\x1b"), none, "\x1b"),
                (named(NamedKey::Escape), None, CTRL, "\x1b"),
                (named(NamedKey::Escape), None, ALT, "\x1b\x1b"),
            ],
            mode,
        );

        let lnm = TermMode::LINE_FEED_NEW_LINE;
        check_encoded(
            &[
                (named(NamedKey::Enter), None, none, "\r\n"),
                (named(NamedKey::Enter), None, ALT, "\x1b\r\n"),
            ],
            lnm,
        );
    }

    #[test]
    fn cursor_keys_application_mode_and_modifier_csi() {
        let none = ModifiersState::empty();
        let mode = TermMode::empty();
        let app = TermMode::APP_CURSOR;

        check_named(&[
            (NamedKey::ArrowUp, none, mode, "\x1b[A"),
            (NamedKey::ArrowUp, none, app, "\x1bOA"),
            (NamedKey::ArrowDown, none, mode, "\x1b[B"),
            (NamedKey::ArrowRight, none, mode, "\x1b[C"),
            (NamedKey::ArrowLeft, none, mode, "\x1b[D"),
            (NamedKey::Home, none, mode, "\x1b[H"),
            (NamedKey::Home, none, app, "\x1bOH"),
            (NamedKey::End, none, mode, "\x1b[F"),
            (NamedKey::End, none, app, "\x1bOF"),
            (NamedKey::ArrowLeft, CTRL, mode, "\x1b[1;5D"),
            (NamedKey::ArrowLeft, CTRL, app, "\x1b[1;5D"),
            (NamedKey::ArrowUp, SHIFT | ALT, mode, "\x1b[1;4A"),
            (NamedKey::ArrowUp, SUPER, mode, "\x1b[1;9A"),
            (NamedKey::Home, CTRL, app, "\x1b[1;5H"),
            (NamedKey::End, SHIFT, mode, "\x1b[1;2F"),
        ]);

        check_named(&[
            (NamedKey::Insert, none, mode, "\x1b[2~"),
            (NamedKey::Delete, none, mode, "\x1b[3~"),
            (NamedKey::PageUp, none, mode, "\x1b[5~"),
            (NamedKey::PageDown, none, mode, "\x1b[6~"),
            (NamedKey::Delete, CTRL, mode, "\x1b[3;5~"),
            (NamedKey::PageUp, ALT, mode, "\x1b[5;3~"),
            (NamedKey::Insert, SHIFT | CTRL, mode, "\x1b[2;6~"),
        ]);

        check_named(&[
            (NamedKey::F1, none, mode, "\x1bOP"),
            (NamedKey::F2, none, mode, "\x1bOQ"),
            (NamedKey::F3, none, mode, "\x1bOR"),
            (NamedKey::F4, none, mode, "\x1bOS"),
            (NamedKey::F4, none, app, "\x1bOS"),
            (NamedKey::F1, SHIFT, mode, "\x1b[1;2P"),
            (NamedKey::F4, CTRL, mode, "\x1b[1;5S"),
            (NamedKey::F5, none, mode, "\x1b[15~"),
            (NamedKey::F6, none, mode, "\x1b[17~"),
            (NamedKey::F7, none, mode, "\x1b[18~"),
            (NamedKey::F8, none, mode, "\x1b[19~"),
            (NamedKey::F9, none, mode, "\x1b[20~"),
            (NamedKey::F10, none, mode, "\x1b[21~"),
            (NamedKey::F11, none, mode, "\x1b[23~"),
            (NamedKey::F12, none, mode, "\x1b[24~"),
            (NamedKey::F5, SHIFT, mode, "\x1b[15;2~"),
            (NamedKey::F12, ALT, mode, "\x1b[24;3~"),
            (NamedKey::F13, none, mode, ""),
        ]);
    }

    #[test]
    fn bare_modifiers_and_unknown_keys_produce_nothing() {
        let mode = TermMode::empty();
        let none = ModifiersState::empty();
        for key in [
            NamedKey::Shift,
            NamedKey::Control,
            NamedKey::Alt,
            NamedKey::Super,
            NamedKey::CapsLock,
            NamedKey::NumLock,
        ] {
            assert!(encode(&named(key), None, none, mode).is_empty());
        }
    }

    #[test]
    fn keypad_ss3_sequences_in_app_keypad_mode() {
        let none = ModifiersState::empty();
        check_keypad(&[
            (character("0"), none, "\x1bOp"),
            (character("1"), none, "\x1bOq"),
            (character("2"), none, "\x1bOr"),
            (character("3"), none, "\x1bOs"),
            (character("4"), none, "\x1bOt"),
            (character("5"), none, "\x1bOu"),
            (character("6"), none, "\x1bOv"),
            (character("7"), none, "\x1bOw"),
            (character("8"), none, "\x1bOx"),
            (character("9"), none, "\x1bOy"),
            (character("*"), none, "\x1bOj"),
            (character("+"), none, "\x1bOk"),
            (character(","), none, "\x1bOl"),
            (character("-"), none, "\x1bOm"),
            (character("."), none, "\x1bOn"),
            (character("/"), none, "\x1bOo"),
            (character("="), none, "\x1bOX"),
            (named(NamedKey::Enter), none, "\x1bOM"),
            (character("1"), SHIFT, "\x1bO2q"),
            (character("+"), ALT, "\x1bO3k"),
            (character("1"), CTRL, "\x1bO5q"),
            (character("*"), CTRL | SHIFT, "\x1bO6j"),
            (character("9"), SUPER, "\x1bO9y"),
            (named(NamedKey::Enter), SHIFT, "\x1bO2M"),
        ]);
    }

    #[test]
    fn keypad_mode_keeps_navigation_and_falls_back() {
        let none = ModifiersState::empty();
        let keypad = TermMode::APP_KEYPAD;
        let cursor = TermMode::APP_CURSOR;
        check_event(&[
            // NumLock off: keypad navigation keys keep the normal cursor logic.
            (
                named(NamedKey::ArrowUp),
                None,
                KeyLocation::Numpad,
                none,
                keypad,
                "\x1b[A",
            ),
            (
                named(NamedKey::ArrowUp),
                None,
                KeyLocation::Numpad,
                none,
                keypad | cursor,
                "\x1bOA",
            ),
            (
                named(NamedKey::ArrowLeft),
                None,
                KeyLocation::Numpad,
                CTRL,
                keypad,
                "\x1b[1;5D",
            ),
            (
                named(NamedKey::Home),
                None,
                KeyLocation::Numpad,
                none,
                keypad,
                "\x1b[H",
            ),
            (
                named(NamedKey::End),
                None,
                KeyLocation::Numpad,
                none,
                keypad,
                "\x1b[F",
            ),
            (
                named(NamedKey::Insert),
                None,
                KeyLocation::Numpad,
                none,
                keypad,
                "\x1b[2~",
            ),
            (
                named(NamedKey::Delete),
                None,
                KeyLocation::Numpad,
                none,
                keypad,
                "\x1b[3~",
            ),
            (
                named(NamedKey::PageUp),
                None,
                KeyLocation::Numpad,
                none,
                keypad,
                "\x1b[5~",
            ),
            (
                named(NamedKey::PageDown),
                None,
                KeyLocation::Numpad,
                none,
                keypad,
                "\x1b[6~",
            ),
            (
                named(NamedKey::F1),
                None,
                KeyLocation::Numpad,
                none,
                keypad,
                "\x1bOP",
            ),
            // Numpad Tab keeps normal Tab handling; keypad Enter ignores newline mode.
            (
                named(NamedKey::Tab),
                None,
                KeyLocation::Numpad,
                none,
                keypad,
                "\t",
            ),
            (
                named(NamedKey::Tab),
                None,
                KeyLocation::Numpad,
                SHIFT,
                keypad,
                "\x1b[Z",
            ),
            (
                named(NamedKey::Enter),
                None,
                KeyLocation::Numpad,
                none,
                keypad | TermMode::LINE_FEED_NEW_LINE,
                "\x1bOM",
            ),
            // Other locations and non-keypad keys forward to encode.
            (
                named(NamedKey::Enter),
                None,
                KeyLocation::Standard,
                none,
                keypad,
                "\r",
            ),
            (
                character("8"),
                Some("8"),
                KeyLocation::Standard,
                none,
                keypad,
                "8",
            ),
            (
                character("8"),
                Some("8"),
                KeyLocation::Numpad,
                none,
                cursor,
                "8",
            ),
            (
                character("8"),
                Some("8"),
                KeyLocation::Left,
                none,
                keypad,
                "8",
            ),
            (
                character("a"),
                Some("a"),
                KeyLocation::Numpad,
                none,
                keypad,
                "a",
            ),
            (
                character("8"),
                Some("8"),
                KeyLocation::Numpad,
                none,
                keypad | cursor,
                "\x1bOx",
            ),
        ]);
    }

    #[test]
    fn super_uses_extended_csi_like_zoot() {
        let mode = TermMode::empty();
        check_encoded(
            &[
                (character("p"), Some("p"), SUPER, "\x1b[27;9;112~"),
                (character("P"), Some("P"), SUPER | SHIFT, "\x1b[27;10;80~"),
                (
                    character("p"),
                    Some("p"),
                    SUPER | CTRL | ALT,
                    "\x1b[27;15;112~",
                ),
                (named(NamedKey::Space), Some(" "), SUPER, "\x1b[27;9;32~"),
                (named(NamedKey::Enter), None, SUPER, "\x1b[27;9;13~"),
                (named(NamedKey::Tab), None, SUPER | SHIFT, "\x1b[27;10;9~"),
                (
                    named(NamedKey::Backspace),
                    None,
                    SUPER | CTRL,
                    "\x1b[27;13;127~",
                ),
                (named(NamedKey::Escape), None, SUPER, "\x1b[27;9;27~"),
            ],
            mode,
        );
    }

    #[test]
    fn modify_other_keys_two_matches_zoot() {
        let mode = TermMode::empty();
        let none = ModifiersState::empty();
        let cases = [
            (character("P"), Some("P"), CTRL | SHIFT, "\x1b[27;6;80~"),
            (character("M"), Some("M"), CTRL | SHIFT, "\x1b[27;6;77~"),
            (character("p"), Some("p"), CTRL, "\x1b[27;5;112~"),
            (character("-"), Some("-"), CTRL, "\x1b[27;5;45~"),
            (character("1"), Some("1"), CTRL, "\x1b[27;5;49~"),
            (named(NamedKey::Tab), None, CTRL, "\x1b[27;5;9~"),
            (named(NamedKey::Tab), None, CTRL | SHIFT, "\x1b[27;6;9~"),
            (named(NamedKey::Backspace), None, CTRL, "\x1b[27;5;127~"),
            (named(NamedKey::Escape), None, CTRL, "\x1b[27;5;27~"),
            (named(NamedKey::Enter), None, ALT, "\x1b[27;3;13~"),
            (named(NamedKey::Enter), None, SHIFT, "\x1b[27;2;13~"),
            (named(NamedKey::Enter), None, none, "\r"),
            (character("A"), Some("A"), SHIFT, "\x1b[27;2;65~"),
            (character("!"), Some("!"), SHIFT, "!"),
            (character("a"), Some("a"), none, "a"),
            (named(NamedKey::Space), Some(" "), SHIFT, " "),
            (named(NamedKey::Space), Some(" "), CTRL, "\x1b[27;5;32~"),
            (named(NamedKey::Shift), None, none, ""),
            (named(NamedKey::ArrowUp), None, CTRL | SHIFT, "\x1b[1;6A"),
            (character("c"), Some("c"), CTRL | ALT, "\x1b[27;7;99~"),
        ];
        for (key, text, mods, expected) in cases {
            let actual = encode_key_mode(&key, text, mods, mode, 2);
            assert_eq!(
                actual.as_slice(),
                expected.as_bytes(),
                "key={key:?}, mods={mods:?}"
            );
        }
        assert_eq!(
            encode_key_mode(&character("c"), Some("c"), CTRL, mode, 1).as_slice(),
            b"\x03"
        );
        assert_eq!(
            legacy_event_parts(
                &character("+"),
                Some("+"),
                KeyLocation::Numpad,
                CTRL,
                TermMode::APP_KEYPAD,
                2,
            )
            .as_slice(),
            b"\x1bO5k"
        );
    }

    #[test]
    fn kitty_reports_shortcut_modifiers_separately_from_typing() {
        let flags = kitty::DISAMBIGUATE | kitty::ALTERNATE | kitty::ALL | kitty::ASSOCIATED;
        for (key, held, expected) in [
            (NamedKey::Shift, ModifiersState::empty(), "\x1b[57441;2u"),
            (NamedKey::Control, SHIFT, "\x1b[57442;6u"),
        ] {
            let key = named(key);
            let event = kitty_event(&key, held, kitty::Kind::Press);
            assert_eq!(
                encode_key_parts(event, TermMode::empty(), flags, 1),
                expected.as_bytes()
            );
            assert!(is_modifier_key(&key));
        }
        assert!(!is_modifier_key(&character("C")));
        assert!(!is_modifier_key(&named(NamedKey::Enter)));
    }

    #[test]
    fn encode_key_dispatch_and_event_types() {
        let none = ModifiersState::empty();
        let mode = TermMode::empty();
        let a = character("a");
        let c = character("c");
        let esc = named(NamedKey::Escape);
        let dispatch = |key: &Key, kind: kitty::Kind, flags: u8, modify: u8| {
            encode_key_parts(kitty_event(key, none, kind), mode, flags, modify)
        };

        assert_eq!(dispatch(&a, kitty::Kind::Press, 0, 1).as_slice(), b"a");
        assert!(dispatch(&a, kitty::Kind::Release, 0, 1).is_empty());
        assert!(dispatch(&a, kitty::Kind::Release, kitty::ALL, 1).is_empty());
        assert_eq!(
            dispatch(&a, kitty::Kind::Press, kitty::EVENTS, 1).as_slice(),
            b"a"
        );
        assert_eq!(
            dispatch(&a, kitty::Kind::Press, kitty::DISAMBIGUATE, 1).as_slice(),
            b"a"
        );
        assert_eq!(
            dispatch(&esc, kitty::Kind::Repeat, kitty::EVENTS, 1).as_slice(),
            b"\x1b[27;1:2u"
        );
        assert_eq!(
            dispatch(&a, kitty::Kind::Release, kitty::EVENTS, 1).as_slice(),
            b"\x1b[97;1:3u"
        );
        assert!(dispatch(&a, kitty::Kind::Release, kitty::DISAMBIGUATE, 1).is_empty());
        assert_eq!(
            dispatch(
                &a,
                kitty::Kind::Release,
                kitty::DISAMBIGUATE | kitty::EVENTS,
                1,
            )
            .as_slice(),
            b"\x1b[97;1:3u"
        );
        assert_eq!(
            dispatch(
                &a,
                kitty::Kind::Press,
                kitty::DISAMBIGUATE | kitty::EVENTS,
                1,
            )
            .as_slice(),
            b"a"
        );
        let ctrl_c = |modify: u8| {
            encode_key_parts(kitty_event(&c, CTRL, kitty::Kind::Press), mode, 0, modify)
        };
        assert_eq!(ctrl_c(2).as_slice(), b"\x1b[27;5;99~");
        assert_eq!(ctrl_c(1).as_slice(), b"\x03");

        let ctrl_a = encode_key_parts(
            kitty_event(&a, CTRL, kitty::Kind::Press),
            mode,
            kitty::DISAMBIGUATE,
            1,
        );
        assert_eq!(ctrl_a.as_slice(), b"\x1b[97;5u");

        let zero = character("0");
        for (flags, expected) in [
            (kitty::EVENTS, "\x1bOp".as_bytes()),
            (kitty::ALL, b"\x1b[57399u"),
        ] {
            let mut event = kitty_event(&zero, none, kitty::Kind::Press);
            event.location = KeyLocation::Numpad;
            event.physical = PhysicalKey::Code(KeyCode::Numpad0);
            let actual = encode_key_parts(event, TermMode::APP_KEYPAD, flags, 1);
            assert_eq!(actual.as_slice(), expected);
        }
    }

    fn event_with<'a>(
        key: &'a Key,
        physical: PhysicalKey,
        mods: ModifiersState,
    ) -> kitty::Event<'a> {
        let mut event = kitty_event(key, mods, kitty::Kind::Press);
        event.physical = physical;
        event
    }

    #[test]
    fn ctrl_fallback_uses_physical_letter_only_for_plain_ctrl() {
        let mode = TermMode::empty();
        let cyr = character("с");
        let upper = character("С");
        let ascii_c = character("c");
        let euro = character("€");
        let physical_c = PhysicalKey::Code(KeyCode::KeyC);
        assert_eq!(
            ctrl_ascii_fallback(&cyr, physical_c, CTRL),
            Some(character("c"))
        );
        assert_eq!(ctrl_ascii_fallback(&cyr, physical_c, CTRL | ALT), None);
        assert_eq!(ctrl_ascii_fallback(&cyr, physical_c, CTRL | SUPER), None);
        let cases = [
            (&cyr, KeyCode::KeyC, CTRL, "\x03"),
            (&upper, KeyCode::KeyC, CTRL | SHIFT, "\x03"),
            (&cyr, KeyCode::KeyC, CTRL | ALT, "\x1bс"),
            (&cyr, KeyCode::KeyC, CTRL | SUPER, "\x1b[27;13;1089~"),
            (&ascii_c, KeyCode::KeyI, CTRL, "\x03"),
            (&cyr, KeyCode::KeyC, ModifiersState::empty(), "с"),
            (&euro, KeyCode::KeyE, ModifiersState::empty(), "€"),
            (&cyr, KeyCode::Numpad5, CTRL, "с"),
        ];
        for (key, code, mods, expected) in cases {
            let actual =
                encode_key_parts(event_with(key, PhysicalKey::Code(code), mods), mode, 0, 1);
            assert_eq!(
                actual.as_slice(),
                expected.as_bytes(),
                "code={code:?}, mods={mods:?}"
            );
        }
        let dead = Key::Dead(Some('´'));
        let unidentified = Key::Unidentified(NativeKey::Unidentified);
        let multi = Key::Character("e\u{301}".into());
        for key in [&dead, &unidentified, &multi] {
            assert_eq!(ctrl_ascii_fallback(key, physical_c, CTRL), None);
        }
        assert!(encode_key_parts(event_with(&dead, physical_c, CTRL), mode, 0, 1).is_empty());
        assert!(
            encode_key_parts(event_with(&unidentified, physical_c, CTRL), mode, 0, 1).is_empty()
        );
    }

    #[test]
    fn ctrl_fallback_keeps_kitty_events_and_modify_other_keys() {
        let mode = TermMode::empty();
        let cyr = character("с");
        let physical = PhysicalKey::Code(KeyCode::KeyC);
        let encode = |kind: kitty::Kind, flags: u8, modify: u8| {
            let mut event = event_with(&cyr, physical, CTRL);
            event.kind = kind;
            encode_key_parts(event, mode, flags, modify)
        };
        assert_eq!(
            encode(kitty::Kind::Press, kitty::DISAMBIGUATE, 1).as_slice(),
            b"\x1b[1089;5u"
        );
        assert_eq!(
            encode(kitty::Kind::Press, kitty::EVENTS, 1).as_slice(),
            "с".as_bytes()
        );
        assert_eq!(
            encode(kitty::Kind::Repeat, kitty::EVENTS, 1).as_slice(),
            b"\x1b[1089;5:2u"
        );
        assert_eq!(
            encode(kitty::Kind::Release, kitty::EVENTS, 1).as_slice(),
            b"\x1b[1089;5:3u"
        );
        assert_eq!(
            encode(kitty::Kind::Press, 0, 2).as_slice(),
            b"\x1b[27;5;1089~"
        );
    }

    #[test]
    fn copy_shortcut_uses_kitty_encoding_and_never_plain_ctrl_c() {
        assert_eq!(copy_shortcut(0, false), Vec::<u8>::new());
        assert_eq!(copy_shortcut(kitty::EVENTS, false), Vec::<u8>::new());
        assert_eq!(copy_shortcut(kitty::DISAMBIGUATE, false), b"\x1b[99;6u");
        assert!(copy_shortcut(kitty::DISAMBIGUATE, true).is_empty());
        let flags = kitty::DISAMBIGUATE | kitty::EVENTS;
        assert_eq!(copy_shortcut(flags, false), b"\x1b[99;6u");
        assert_eq!(copy_shortcut(flags, true), b"\x1b[99;6:3u");
        assert_ne!(copy_shortcut(flags, false), b"\x03");
    }

    #[test]
    fn paste_filters_controls_and_normalizes_newlines() {
        let mode = TermMode::empty();
        let bracketed = TermMode::BRACKETED_PASTE;
        let text = "a\r\nb\nc\rd\te\x1b[201~f\x00g\x7f";
        let cases = [
            (text, mode, "a\rb\rc\rd\te[201~fg"),
            (text, bracketed, "\x1b[200~a\nb\nc\nd\te[201~fg\x1b[201~"),
            (
                "a\r\n\x1b[201~b\x03",
                bracketed,
                "\x1b[200~a\n[201~b\x1b[201~",
            ),
            ("你好\n", bracketed, "\x1b[200~你好\n\x1b[201~"),
            ("", bracketed, "\x1b[200~\x1b[201~"),
            ("", mode, ""),
            (
                "x",
                TermMode::APP_CURSOR | TermMode::LINE_FEED_NEW_LINE,
                "x",
            ),
        ];
        for (input, paste_mode, expected) in cases {
            let actual = paste(input, paste_mode);
            assert_eq!(actual.as_slice(), expected.as_bytes(), "input={input:?}");
        }
    }

    #[test]
    fn paste_max_input_includes_marker_overhead() {
        let text = "x".repeat(MAX_PASTE_BYTES);
        let bracketed = paste(&text, TermMode::BRACKETED_PASTE);
        assert_eq!(
            bracketed.len(),
            MAX_PASTE_BYTES + BRACKETED_PASTE_MARKER_BYTES
        );
    }
}
