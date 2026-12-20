//! Shared terminal model types.
use bitflags::bitflags;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowSize {
    pub num_cols: u16,
    pub num_lines: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl Default for WindowSize {
    fn default() -> Self {
        Self {
            num_cols: 90,
            num_lines: 28,
            cell_width: 8,
            cell_height: 16,
        }
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TermMode: u32 {
        const NONE = 0;
        const APP_CURSOR = 1 << 0;
        const APP_KEYPAD = 1 << 1;
        const LINE_FEED_NEW_LINE = 1 << 2;
        const BRACKETED_PASTE = 1 << 3;
        const ALT_SCREEN = 1 << 4;
        const FOCUS_IN_OUT = 1 << 5;
        const MOUSE_REPORT_CLICK = 1 << 6;
        const MOUSE_MOTION = 1 << 7;
        const MOUSE_DRAG = 1 << 8;
        const MOUSE_MODE = Self::MOUSE_REPORT_CLICK.bits() | Self::MOUSE_MOTION.bits() | Self::MOUSE_DRAG.bits();
        const UTF8_MOUSE = 1 << 9;
        const SGR_MOUSE = 1 << 10;
        const ALTERNATE_SCROLL = 1 << 11;
    }
}

impl Default for TermMode {
    fn default() -> Self {
        Self::ALTERNATE_SCROLL
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorShape {
    #[default]
    Beam,
    Block,
    Underline,
    Hollow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Foreground,
    Background,
    Cursor,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct StyleFlags: u8 {
        const BOLD = 1 << 0;
        const DIM = 1 << 1;
        const ITALIC = 1 << 2;
        const UNDERLINE = 1 << 3;
        const BLINK = 1 << 4;
        const INVERSE = 1 << 5;
        const HIDDEN = 1 << 6;
        const STRIKE = 1 << 7;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    /// `Color::Foreground` represents an unset underline color.
    pub underline_color: Color,
    pub flags: StyleFlags,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            fg: Color::Foreground,
            bg: Color::Background,
            underline_color: Color::Foreground,
            flags: StyleFlags::empty(),
        }
    }
}

const EXTRA_SCALARS: u8 = 3;
const EXTRA_BYTES: usize = 12;
const EXTRA_LEN_MASK: u8 = 0x0f;
const EXTRA_COUNT_SHIFT: u8 = 4;
const ZWJ_BYTES: &[u8] = "\u{200d}".as_bytes();

/// Inline storage for up to three combining scalars attached to a cell.
///
/// `bytes` keeps the UTF-8 encoding and `packed` stores the visible byte
/// length in its low nibble and the scalar count in its high nibble. Unused
/// trailing bytes are ignored by comparisons, formatting and `clear`.
#[derive(Clone, Copy, Default)]
pub struct Extra {
    bytes: [u8; EXTRA_BYTES],
    packed: u8,
}

impl Extra {
    fn byte_len(&self) -> usize {
        usize::from(self.packed & EXTRA_LEN_MASK)
    }

    fn scalar_count(&self) -> u8 {
        self.packed >> EXTRA_COUNT_SHIFT
    }

    fn as_str(&self) -> &str {
        let len = self.byte_len();
        if len == 0 {
            return "";
        }
        std::str::from_utf8(&self.bytes[..len]).unwrap_or("")
    }

    pub fn is_empty(&self) -> bool {
        self.byte_len() == 0
    }

    pub fn ends_with_zwj(&self) -> bool {
        self.bytes[..self.byte_len()].ends_with(ZWJ_BYTES)
    }

    pub fn is_full(&self) -> bool {
        self.scalar_count() >= EXTRA_SCALARS
    }

    pub fn push(&mut self, ch: char) {
        if self.is_full() {
            return;
        }
        let mut encoded = [0u8; 4];
        let encoded = ch.encode_utf8(&mut encoded).as_bytes();
        let len = self.byte_len();
        self.bytes[len..len + encoded.len()].copy_from_slice(encoded);
        let len = len + encoded.len();
        let count = self.scalar_count() + 1;
        debug_assert!(len <= EXTRA_BYTES && count <= EXTRA_SCALARS);
        self.packed = (len as u8) | (count << EXTRA_COUNT_SHIFT);
    }

    pub fn clear(&mut self) {
        self.packed = 0;
    }
}

impl std::ops::Deref for Extra {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Debug for Extra {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq for Extra {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for Extra {}

impl PartialEq<&str> for Extra {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub extra: Extra,
    pub width: u8,
    pub style: Style,
    /// Distinguishes a printed space from an unused blank cell during reflow.
    pub explicit_space: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            extra: Extra::default(),
            width: 1,
            style: Style::default(),
            explicit_space: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Row {
    pub cells: Vec<Cell>,
    pub wrapped: bool,
}

impl Row {
    pub fn new(cols: usize) -> Self {
        Self {
            cells: vec![Cell::default(); cols],
            wrapped: false,
        }
    }
}

pub type Colors = [Option<u32>; 259];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_style_keeps_foreground_and_background_distinct() {
        let style = Style::default();
        assert_eq!(style.fg, Color::Foreground);
        assert_eq!(style.bg, Color::Background);
        assert_eq!(style.underline_color, Color::Foreground);
        assert!(style.flags.is_empty());
        assert_ne!(style.fg, style.bg);
        assert_eq!(Cell::default().style, style);
        assert!(!Cell::default().explicit_space);
    }

    #[test]
    fn style_flags_cover_all_eight_independent_bits() {
        let flags = [
            (StyleFlags::BOLD, 1 << 0),
            (StyleFlags::DIM, 1 << 1),
            (StyleFlags::ITALIC, 1 << 2),
            (StyleFlags::UNDERLINE, 1 << 3),
            (StyleFlags::BLINK, 1 << 4),
            (StyleFlags::INVERSE, 1 << 5),
            (StyleFlags::HIDDEN, 1 << 6),
            (StyleFlags::STRIKE, 1 << 7),
        ];
        for (index, (flag, expected)) in flags.into_iter().enumerate() {
            assert_eq!(flag.bits(), expected);
            for (other_index, (other, _)) in flags.into_iter().enumerate() {
                assert_eq!(index == other_index, flag.intersects(other));
            }
        }
        assert_eq!(StyleFlags::all().bits(), 0xff);
    }

    #[test]
    fn term_mode_default_and_mouse_mode() {
        assert_eq!(TermMode::default(), TermMode::ALTERNATE_SCROLL);
        assert_eq!(TermMode::NONE.bits(), 0);
        assert_eq!(
            TermMode::MOUSE_MODE,
            TermMode::MOUSE_REPORT_CLICK | TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG
        );
        assert!(!TermMode::MOUSE_MODE.contains(TermMode::SGR_MOUSE));
        assert!(!TermMode::default().contains(TermMode::MOUSE_MODE));
    }

    #[test]
    fn extra_is_inline_copy_without_drop() {
        fn assert_copy<T: Copy>() {}

        assert_copy::<Extra>();
        assert_copy::<Cell>();
        assert!(std::mem::size_of::<Cell>() <= 32);
        assert!(!std::mem::needs_drop::<Extra>());
        assert!(!std::mem::needs_drop::<Cell>());
    }

    #[test]
    fn extra_keeps_string_semantics_and_reuses_after_clear() {
        let mut extra = Extra::default();
        assert!(extra.is_empty());
        assert!(!extra.is_full());
        assert_eq!(extra.chars().count(), 0);
        assert!(!extra.ends_with('\u{200d}'));
        assert_eq!(extra, "");
        assert_eq!(&*extra, "");
        assert_eq!(format!("{extra:?}"), format!("{:?}", ""));

        extra.push('\u{1f600}');
        extra.push('\u{1f680}');
        assert!(!extra.is_full());
        extra.push('\u{1f4bb}');
        assert!(extra.is_full());
        assert_eq!(extra, "\u{1f600}\u{1f680}\u{1f4bb}");
        assert_eq!(extra.len(), EXTRA_BYTES);
        assert_eq!(extra.chars().count(), 3);
        assert_eq!(
            format!("{extra:?}"),
            format!("{:?}", "\u{1f600}\u{1f680}\u{1f4bb}")
        );
        extra.push('x');
        assert_eq!(extra, "\u{1f600}\u{1f680}\u{1f4bb}");

        extra.clear();
        assert!(extra.is_empty());
        assert!(!extra.is_full());
        assert_eq!(extra, "");
        assert_eq!(&*extra, "");

        extra.push('\u{301}');
        assert_eq!(extra, "\u{301}");
        extra.push('\u{200d}');
        assert!(extra.ends_with('\u{200d}'));
        extra.push('\u{1f4bb}');
        assert!(extra.is_full());
        assert_eq!(extra, "\u{301}\u{200d}\u{1f4bb}");
        assert_eq!(extra.chars().count(), 3);
        extra.push('x');
        assert_eq!(extra, "\u{301}\u{200d}\u{1f4bb}");
        let mut out = String::new();
        out.push_str(&extra);
        assert_eq!(out, "\u{301}\u{200d}\u{1f4bb}");
    }

    #[test]
    fn extra_equality_ignores_tail_and_matches_same_text() {
        let mut reused = Extra::default();
        reused.push('\u{1f600}');
        reused.push('\u{1f680}');
        reused.push('\u{1f4bb}');
        reused.clear();
        reused.push('\u{301}');

        let mut fresh = Extra::default();
        fresh.push('\u{301}');
        assert_eq!(reused, fresh);
        assert_eq!(format!("{reused:?}"), format!("{fresh:?}"));
        assert_eq!(&*reused, "\u{301}");

        let mut other = Extra::default();
        other.push('\u{301}');
        assert_eq!(reused, other);
        other.clear();
        assert_eq!(other, Extra::default());
        assert_ne!(reused, other);

        let cell = Cell::default();
        assert!(cell.extra.is_empty());
        assert_eq!(cell.extra, "");
        assert_eq!(cell.extra.chars().count(), 0);
    }

    #[test]
    fn extra_zwj_and_empty_checks_use_visible_bytes() {
        let mut extra = Extra::default();
        assert!(extra.is_empty());
        assert!(!extra.ends_with_zwj());

        extra.push('\u{301}');
        assert!(!extra.is_empty());
        assert!(!extra.ends_with_zwj());
        extra.push('\u{200d}');
        assert!(extra.ends_with_zwj());
        extra.push('\u{1f4bb}');
        assert!(!extra.ends_with_zwj());

        extra.clear();
        assert!(extra.is_empty());
        assert!(!extra.ends_with_zwj());

        extra.push('\u{200d}');
        assert!(extra.ends_with_zwj());
        extra.clear();
        assert!(extra.is_empty());
        assert!(!extra.ends_with_zwj());
    }
}
