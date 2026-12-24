//! SGR text attributes and OSC color/title control sequences.

use std::io::Write as _;

use crate::model::{Color, Colors, Style, StyleFlags};
use crate::palette;

/// Apply SGR parameters from a CSI `m` sequence.
///
/// `params` holds the raw bytes between `CSI` and `m`. Empty fields reset the
/// style like `CSI 0 m`, and malformed fields are ignored.
pub fn sgr(style: &mut Style, params: &[u8]) {
    let mut fields = params.split(|&byte| byte == b';');
    while let Some(field) = fields.next() {
        let mut sub = field.split(|&byte| byte == b':');
        let digits = sub.next().unwrap_or_default();
        let value: u8 = if digits.is_empty() {
            0
        } else {
            let Some(value) = number::<u8>(digits) else {
                continue;
            };
            value
        };
        let colon = field.len() != digits.len();
        match value {
            0 => *style = Style::default(),
            1 => style.flags.insert(StyleFlags::BOLD),
            2 => style.flags.insert(StyleFlags::DIM),
            3 => style.flags.insert(StyleFlags::ITALIC),
            4 => {
                let underline = match sub.next() {
                    Some(kind) => number::<u8>(kind).is_none_or(|kind| kind != 0),
                    None => true,
                };
                style.flags.set(StyleFlags::UNDERLINE, underline);
            }
            5 | 6 => style.flags.insert(StyleFlags::BLINK),
            7 => style.flags.insert(StyleFlags::INVERSE),
            8 => style.flags.insert(StyleFlags::HIDDEN),
            9 => style.flags.insert(StyleFlags::STRIKE),
            21 => style.flags.insert(StyleFlags::UNDERLINE),
            22 => style.flags.remove(StyleFlags::BOLD | StyleFlags::DIM),
            23 => style.flags.remove(StyleFlags::ITALIC),
            24 => style.flags.remove(StyleFlags::UNDERLINE),
            25 => style.flags.remove(StyleFlags::BLINK),
            27 => style.flags.remove(StyleFlags::INVERSE),
            28 => style.flags.remove(StyleFlags::HIDDEN),
            29 => style.flags.remove(StyleFlags::STRIKE),
            30..=37 => style.fg = Color::Indexed(value - 30),
            40..=47 => style.bg = Color::Indexed(value - 40),
            90..=97 => style.fg = Color::Indexed(value - 90 + 8),
            100..=107 => style.bg = Color::Indexed(value - 100 + 8),
            38 | 48 | 58 => {
                let color = if colon {
                    extended(&mut sub, true)
                } else {
                    extended(&mut fields, false)
                };
                if let Some(color) = color {
                    match value {
                        38 => style.fg = color,
                        48 => style.bg = color,
                        _ => style.underline_color = color,
                    }
                }
            }
            39 => style.fg = Color::Foreground,
            49 => style.bg = Color::Background,
            59 => style.underline_color = Color::Foreground,
            _ => {}
        }
    }
}

/// Apply an OSC control string payload without the `ESC ]` prefix or
/// terminator. Queries append replies, and clipboard sequences are ignored.
pub fn osc(
    data: &[u8],
    colors: &mut Colors,
    color_overrides: &mut [bool; 259],
    title: &mut Option<String>,
    replies: &mut Vec<u8>,
    defaults: &Colors,
) {
    let (op_bytes, text) = match data.iter().position(|&byte| byte == b';') {
        Some(index) => (&data[..index], &data[index + 1..]),
        None => (data, &[][..]),
    };
    let Some(op) = number::<u16>(op_bytes) else {
        return;
    };
    match op {
        0 | 2 => set_title(title, text),
        4 => set_indexed_colors(text, colors, color_overrides, replies),
        10..=12 => {
            let (slot, color) = match op {
                10 => (256, Color::Foreground),
                11 => (257, Color::Background),
                _ => (258, Color::Cursor),
            };
            if text == b"?" {
                push_color_reply(replies, op, None, palette::resolve(color, colors));
            } else if let Some(rgb) = parse_color(text) {
                colors[slot] = Some(rgb);
                color_overrides[slot] = true;
            }
        }
        104 => reset_indexed_colors(text, colors, color_overrides, defaults),
        110 => {
            colors[256] = defaults[256];
            color_overrides[256] = false;
        }
        111 => {
            colors[257] = defaults[257];
            color_overrides[257] = false;
        }
        112 => {
            colors[258] = defaults[258];
            color_overrides[258] = false;
        }
        // OSC 52 clipboard access and other control strings are ignored.
        _ => {}
    }
}

fn extended<'a>(parts: &mut impl Iterator<Item = &'a [u8]>, colon: bool) -> Option<Color> {
    let kind = number::<u8>(parts.next()?)?;
    if kind == 5 {
        return Some(Color::Indexed(number::<u8>(parts.next()?)?));
    }
    if kind != 2 {
        return None;
    }
    let mut r = parts.next()?;
    let mut g = parts.next()?;
    let mut b = parts.next()?;
    if colon && let Some(last) = parts.next() {
        r = g;
        g = b;
        b = last;
    }
    Some(Color::Rgb(number(r)?, number(g)?, number(b)?))
}

fn set_title(title: &mut Option<String>, text: &[u8]) {
    let filtered: String = String::from_utf8_lossy(text)
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    *title = Some(filtered);
}

fn set_indexed_colors(
    text: &[u8],
    colors: &mut Colors,
    color_overrides: &mut [bool; 259],
    replies: &mut Vec<u8>,
) {
    let mut parts = tokens(text);
    while let Some(index) = parts.next() {
        let Some(index) = number::<u8>(index) else {
            break;
        };
        let Some(spec) = parts.next() else {
            break;
        };
        if spec == b"?" {
            let rgb = palette::resolve(Color::Indexed(index), colors);
            push_color_reply(replies, 4, Some(index), rgb);
        } else if let Some(rgb) = parse_color(spec) {
            let slot = usize::from(index);
            colors[slot] = Some(rgb);
            color_overrides[slot] = true;
        }
    }
}

fn reset_indexed_colors(
    text: &[u8],
    colors: &mut Colors,
    color_overrides: &mut [bool; 259],
    defaults: &Colors,
) {
    if text.is_empty() {
        colors[..256].copy_from_slice(&defaults[..256]);
        color_overrides[..256].fill(false);
        return;
    }
    for index in tokens(text) {
        let Some(index) = number::<u8>(index) else {
            break;
        };
        let index = usize::from(index);
        colors[index] = defaults[index];
        color_overrides[index] = false;
    }
}

fn tokens(text: &[u8]) -> impl Iterator<Item = &[u8]> + '_ {
    text.split(|&byte| byte == b';')
        .filter(|part| !part.is_empty())
}

fn parse_color(spec: &[u8]) -> Option<u32> {
    if let Some(hex) = spec.strip_prefix(b"#") {
        return if hex.len() == 6 { hex_value(hex) } else { None };
    }
    let rest = spec.strip_prefix(b"rgb:")?;
    let mut parts = rest.split(|&byte| byte == b'/');
    let mut rgb = 0u32;
    for _ in 0..3 {
        let component = parts.next()?;
        if component.is_empty() || component.len() > 4 {
            return None;
        }
        let value = hex_value(component)?;
        let max = (1u32 << (4 * component.len())) - 1;
        rgb = (rgb << 8) | ((value * 255 + max / 2) / max);
    }
    if parts.next().is_some() {
        return None;
    }
    Some(rgb)
}

fn push_color_reply(replies: &mut Vec<u8>, op: u16, index: Option<u8>, rgb: u32) {
    let _ = write!(replies, "\x1b]{op};");
    if let Some(index) = index {
        let _ = write!(replies, "{index};");
    }
    let red = ((rgb >> 16) & 0xff) * 257;
    let green = ((rgb >> 8) & 0xff) * 257;
    let blue = (rgb & 0xff) * 257;
    let _ = write!(replies, "rgb:{red:04x}/{green:04x}/{blue:04x}\x1b\\");
}

fn number<T: TryFrom<u32>>(bytes: &[u8]) -> Option<T> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0u32;
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u32::from(byte - b'0'))?;
    }
    T::try_from(value).ok()
}

fn hex_value(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0u32;
    for &byte in bytes {
        value = (value << 4) | hex_digit(byte)?;
    }
    Some(value)
}

fn hex_digit(byte: u8) -> Option<u32> {
    match byte {
        b'0'..=b'9' => Some(u32::from(byte - b'0')),
        b'a'..=b'f' => Some(u32::from(byte - b'a' + 10)),
        b'A'..=b'F' => Some(u32::from(byte - b'A' + 10)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ColorScheme, Config};
    use crate::model::{Color, Colors, Style, StyleFlags};
    use crate::palette;

    fn defaults() -> Colors {
        palette::defaults(&Config::default(), ColorScheme::Dark)
    }

    fn reply_text(replies: &[u8]) -> &str {
        std::str::from_utf8(replies).expect("replies are ASCII")
    }

    #[test]
    fn sgr_attributes_ansi_and_resets() {
        let mut style = Style::default();
        sgr(&mut style, b"1;2;3;4;5;7;8;9;31;44");
        assert_eq!(style.flags, StyleFlags::all());
        assert_eq!(style.fg, Color::Indexed(1));
        assert_eq!(style.bg, Color::Indexed(4));

        sgr(&mut style, b"22;23;24;25;27;28;29;39;49");
        assert!(style.flags.is_empty());
        assert_eq!(style.fg, Color::Foreground);
        assert_eq!(style.bg, Color::Background);

        sgr(&mut style, b"6");
        assert!(style.flags.contains(StyleFlags::BLINK));
        sgr(&mut style, b"25");
        assert!(!style.flags.contains(StyleFlags::BLINK));

        sgr(&mut style, b"91;104;21");
        assert_eq!(style.fg, Color::Indexed(9));
        assert_eq!(style.bg, Color::Indexed(12));
        assert!(style.flags.contains(StyleFlags::UNDERLINE));

        sgr(&mut style, b"4:0");
        assert!(!style.flags.contains(StyleFlags::UNDERLINE));
        sgr(&mut style, b"4:3");
        assert!(style.flags.contains(StyleFlags::UNDERLINE));

        sgr(&mut style, b"1;31");
        sgr(&mut style, b"");
        assert_eq!(style, Style::default());
        sgr(&mut style, b"1;31");
        sgr(&mut style, b"0");
        assert_eq!(style, Style::default());
    }

    #[test]
    fn sgr_extended_colors_and_malformed_input() {
        let mut style = Style::default();
        sgr(&mut style, b"1;38:2::10:20:30;48;2;255;0;1;4:3;58:5:42");
        assert_eq!(style.fg, Color::Rgb(10, 20, 30));
        assert_eq!(style.bg, Color::Rgb(255, 0, 1));
        assert_eq!(style.underline_color, Color::Indexed(42));
        assert!(style.flags.contains(StyleFlags::UNDERLINE));
        assert!(style.flags.contains(StyleFlags::BOLD));

        sgr(&mut style, b"38;5;196;48:5:21");
        assert_eq!(style.fg, Color::Indexed(196));
        assert_eq!(style.bg, Color::Indexed(21));

        sgr(&mut style, b"38:2:1:2:3");
        assert_eq!(style.fg, Color::Rgb(1, 2, 3));

        sgr(&mut style, b"58:2::9:8:7");
        assert_eq!(style.underline_color, Color::Rgb(9, 8, 7));
        sgr(&mut style, b"59");
        assert_eq!(style.underline_color, Color::Foreground);

        let unchanged = style;
        let malformed: &[&[u8]] = &[
            b"38",
            b"38;",
            b"38;5",
            b"38;5;300",
            b"38;2;1;2",
            b"38:2::1:2",
            b"38:9",
            b"31x",
            b"999",
            b"38:5",
            b"38:2:1:2",
            b"\xff\xfe",
        ];
        for params in malformed {
            sgr(&mut style, params);
            assert_eq!(style, unchanged, "params {params:?}");
        }
    }

    #[test]
    fn osc_title_filters_controls_and_ignores_clipboard() {
        let mut colors: Colors = [None; 259];
        let mut overrides = [false; 259];
        let defaults = defaults();
        let mut title = None;
        let mut replies = Vec::new();

        osc(
            b"0;hello",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(title.as_deref(), Some("hello"));

        osc(
            b"2;bad\x07title\x1b\n\r\x7f ok",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(title.as_deref(), Some("badtitle ok"));

        osc(
            "2;终端 — 标题".as_bytes(),
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(title.as_deref(), Some("终端 — 标题"));

        osc(
            "2;a\u{0085}b".as_bytes(),
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(title.as_deref(), Some("ab"));

        osc(
            b"2;\x01\x02",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(title.as_deref(), Some(""));

        title = Some("keep".to_string());
        let colors_before = colors;
        osc(
            b"52;c;c2VjcmV0",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"8;id=https://example.com;link",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(colors, colors_before);
        assert_eq!(title.as_deref(), Some("keep"));
        assert!(replies.is_empty());
    }

    #[test]
    fn osc_colors_set_query_and_reset() {
        let defaults = defaults();
        assert_eq!(defaults[258], Some(0xffffff));
        let mut colors = defaults;
        let mut overrides = [false; 259];
        let mut title = None;
        let mut replies = Vec::new();

        osc(
            b"4;1;#123456;2;rgb:ff/00/80;5;#ABCDEF",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(colors[1], Some(0x123456));
        assert_eq!(colors[2], Some(0xff0080));
        assert_eq!(colors[5], Some(0xabcdef));
        assert!(overrides[1] && overrides[2] && overrides[5] && !overrides[3]);
        assert!(replies.is_empty());

        replies.extend_from_slice(b"pre");
        osc(
            b"4;1;?",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(reply_text(&replies), "pre\x1b]4;1;rgb:1212/3434/5656\x1b\\");
        replies.clear();

        osc(
            b"4;3;?",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(reply_text(&replies), "\x1b]4;3;rgb:f9f9/e2e2/afaf\x1b\\");
        replies.clear();

        osc(
            b"10;#010203",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"11;rgb:1/2/3",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"12;rgb:ffff/0000/8080",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(colors[256], Some(0x010203));
        assert_eq!(colors[257], Some(0x112233));
        assert_eq!(colors[258], Some(0xff0080));
        assert!(overrides[256] && overrides[257] && overrides[258]);
        assert_eq!(palette::resolve(Color::Foreground, &colors), 0x010203);
        assert_eq!(palette::resolve(Color::Background, &colors), 0x112233);
        assert_eq!(palette::resolve(Color::Cursor, &colors), 0xff0080);

        osc(
            b"10;?",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"11;?",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"12;?",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(
            reply_text(&replies),
            "\x1b]10;rgb:0101/0202/0303\x1b\\\
             \x1b]11;rgb:1111/2222/3333\x1b\\\
             \x1b]12;rgb:ffff/0000/8080\x1b\\"
        );
        replies.clear();

        osc(
            b"4;1;bad",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"10;rgb:1/2",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"11;#12345",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"12;rgb:zz/00/00",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"10;rgb:1/2/3/4",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(colors[1], Some(0x123456));
        assert_eq!(colors[256], Some(0x010203));
        assert_eq!(colors[257], Some(0x112233));
        assert_eq!(colors[258], Some(0xff0080));
        assert!(replies.is_empty());

        osc(
            b"104;1",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(colors[1], defaults[1]);
        assert_eq!(colors[1], Some(0xf38ba8));
        assert_eq!(colors[2], Some(0xff0080));
        assert!(!overrides[1] && overrides[2]);
        osc(
            b"104",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(&colors[..256], &defaults[..256]);
        assert!(overrides[..256].iter().all(|&flag| !flag));
        assert_eq!(colors[256], Some(0x010203));

        osc(
            b"110",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"111;",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"112",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(&colors[256..], &defaults[256..]);
        assert!(overrides[256..].iter().all(|&flag| !flag));

        osc(
            b"10;?",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"11;?",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"12;?",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(
            reply_text(&replies),
            "\x1b]10;rgb:cdcd/d6d6/f4f4\x1b\\\
             \x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\\
             \x1b]12;rgb:ffff/ffff/ffff\x1b\\"
        );
    }

    #[test]
    fn osc_resets_restore_configured_defaults() {
        let mut defaults = defaults();
        defaults[1] = Some(0x111111);
        defaults[4] = Some(0x222222);
        defaults[256] = Some(0x333333);
        defaults[257] = Some(0x444444);
        defaults[258] = Some(0x555555);
        let mut colors = defaults;
        let mut overrides = [false; 259];
        let mut title = None;
        let mut replies = Vec::new();

        osc(
            b"4;1;#abcdef;4;#010203",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"10;#102030",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"11;#405060",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"12;#708090",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(colors[1], Some(0xabcdef));
        assert_eq!(colors[4], Some(0x010203));
        assert_eq!(colors[256], Some(0x102030));
        assert_eq!(colors[257], Some(0x405060));
        assert_eq!(colors[258], Some(0x708090));

        osc(
            b"104;1",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(colors[1], Some(0x111111));
        assert_eq!(colors[4], Some(0x010203));
        osc(
            b"104",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(&colors[..256], &defaults[..256]);
        assert_eq!(colors[256], Some(0x102030));

        osc(
            b"10;#102030",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"11;#405060",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"12;#708090",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        osc(
            b"110",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(colors[256], Some(0x333333));
        assert_eq!(colors[257], Some(0x405060));
        osc(
            b"111;",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(colors[257], Some(0x444444));
        assert_eq!(colors[258], Some(0x708090));
        osc(
            b"112",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(colors[258], Some(0x555555));

        osc(
            b"10;?",
            &mut colors,
            &mut overrides,
            &mut title,
            &mut replies,
            &defaults,
        );
        assert_eq!(reply_text(&replies), "\x1b]10;rgb:3333/3333/3333\x1b\\");
    }

    #[test]
    fn osc_malformed_and_unknown_are_ignored() {
        let defaults = defaults();
        let mut colors = defaults;
        let mut overrides = [false; 259];
        colors[1] = Some(0xabcdef);
        let mut title = Some("keep".to_string());
        let mut replies = Vec::new();

        let inputs: &[&[u8]] = &[
            b"",
            b";",
            b"x;1",
            b"65536;1",
            b"4",
            b"4;",
            b"4;1",
            b"4;999;#fff",
            b"4;1;bad;2;#00ff00",
            b"10",
            b"10;",
            b"11;rgb:1/2/3/4",
            b"12;#1234567",
            b"52;c;SGVsbG8=",
            b"1337;File=inline=1:AAAA",
        ];
        for input in inputs {
            osc(
                input,
                &mut colors,
                &mut overrides,
                &mut title,
                &mut replies,
                &defaults,
            );
        }

        assert_eq!(colors[1], Some(0xabcdef));
        assert_eq!(colors[2], Some(0x00ff00));
        assert!(overrides[2] && !overrides[1]);
        assert_eq!(title.as_deref(), Some("keep"));
        assert!(replies.is_empty());
    }
}
