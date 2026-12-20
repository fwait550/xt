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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    /// `Color::Foreground` represents an unset underline color.
    pub underline_color: Color,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub blink: bool,
    pub inverse: bool,
    pub hidden: bool,
    pub strike: bool,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            fg: Color::Foreground,
            bg: Color::Background,
            underline_color: Color::Foreground,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            blink: false,
            inverse: false,
            hidden: false,
            strike: false,
        }
    }
}

const EXTRA_SCALARS: usize = 3;
const EXTRA_BYTES: usize = 12;

#[derive(Clone)]
struct ExtraBuffer {
    len: u8,
    bytes: [u8; EXTRA_BYTES],
}

/// Sparse storage for up to three combining scalars attached to a cell.
///
/// Empty cells store no allocation; non-empty marks share one boxed buffer.
#[derive(Clone, Default)]
pub struct Extra(Option<Box<ExtraBuffer>>);

impl Extra {
    fn as_str(&self) -> &str {
        match &self.0 {
            Some(buffer) => {
                let len = usize::from(buffer.len);
                std::str::from_utf8(&buffer.bytes[..len]).unwrap_or("")
            }
            None => "",
        }
    }

    pub fn push(&mut self, ch: char) {
        if self.as_str().chars().count() >= EXTRA_SCALARS {
            return;
        }
        let mut encoded = [0u8; 4];
        let encoded = ch.encode_utf8(&mut encoded).as_bytes();
        let buffer = self.0.get_or_insert_with(|| {
            Box::new(ExtraBuffer {
                len: 0,
                bytes: [0; EXTRA_BYTES],
            })
        });
        let start = usize::from(buffer.len);
        buffer.bytes[start..start + encoded.len()].copy_from_slice(encoded);
        buffer.len += encoded.len() as u8;
    }

    pub fn clear(&mut self) {
        self.0 = None;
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

#[derive(Debug, Clone, PartialEq, Eq)]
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
        assert!(!style.blink);
        assert_ne!(style.fg, style.bg);
        assert_eq!(Cell::default().style, style);
        assert!(!Cell::default().explicit_space);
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
    fn extra_is_sparse_and_behaves_like_a_string() {
        assert_eq!(std::mem::size_of::<Extra>(), std::mem::size_of::<usize>());

        let mut extra = Extra::default();
        assert!(extra.is_empty());
        assert_eq!(extra.chars().count(), 0);
        assert!(!extra.ends_with('\u{200d}'));
        assert_eq!(extra, "");
        assert_eq!(&*extra, "");

        extra.push('\u{301}');
        assert!(!extra.is_empty());
        assert_eq!(extra, "\u{301}");
        assert_eq!(extra.chars().count(), 1);
        extra.push('\u{200d}');
        assert!(extra.ends_with('\u{200d}'));
        assert_eq!(&*extra, "\u{301}\u{200d}");
        let mut out = String::new();
        out.push_str(&extra);
        assert_eq!(out, "\u{301}\u{200d}");

        extra.clear();
        assert!(extra.is_empty());
        assert_eq!(extra, "");
        assert_eq!(&*extra, "");

        extra.push('👍');
        extra.push('🏽');
        extra.push('💻');
        assert_eq!(extra, "👍🏽💻");
        assert_eq!(extra.chars().count(), 3);
        extra.push('x');
        assert_eq!(extra, "👍🏽💻");

        let cell = Cell::default();
        assert!(cell.extra.is_empty());
        assert_eq!(cell.extra, "");
        assert_eq!(cell.extra.chars().count(), 0);
    }
}
