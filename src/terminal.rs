//! Terminal state: applies parser events to the grid, tracks modes, cursor,
//! scroll region, alternate screen, selection, and query replies.

use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthChar;

use crate::attributes;
use crate::graphics::Graphics;
use crate::grid::Grid;
use crate::model::{Colors, CursorShape, Row, Style, TermMode, WindowSize};
use crate::parser::{Event, Parser, WIDE_BATCH, wide_two};

mod selection;
mod url;

const NORMAL_HISTORY: usize = 5000;
const ALTERNATE_HISTORY: usize = 0;
/// Bound how long an unterminated DEC synchronized update can hold the display.
const SYNC_TIMEOUT: Duration = Duration::from_millis(150);
const PLACEHOLDER: char = '\u{10eeee}';

pub(crate) enum ClipboardEvent<'a> {
    Copy { text: String, primary: bool },
    Paste(Option<&'a [u8]>, bool),
}

type ClipboardHandler<'a> = dyn FnMut(ClipboardEvent<'_>, &mut Vec<u8>) + 'a;

/// VT100 special graphics, indexed by the original ASCII character `_`..`~`.
const DEC_GRAPHICS: [char; 32] = [
    ' ', '◆', '▒', '␉', '␌', '␍', '␊', '°', '±', '␤', '␋', '┘', '┐', '┌', '└', '┼', '⎺', '⎻', '─',
    '⎼', '⎽', '├', '┤', '┴', '┬', '│', '≤', '≥', 'π', '≠', '£', '·',
];

#[derive(Debug, Clone, Copy, Default)]
struct KeyboardStack {
    current: u8,
    saved: [u8; 8],
    depth: usize,
}

impl KeyboardStack {
    fn push(&mut self, value: u8) {
        if self.depth == self.saved.len() {
            self.saved.copy_within(1.., 0);
            self.depth -= 1;
        }
        self.saved[self.depth] = self.current;
        self.depth += 1;
        self.current = value & 0x1f;
    }

    fn pop(&mut self, count: usize) {
        self.current = if count > self.depth {
            0
        } else {
            self.saved[self.depth - count]
        };
        self.depth = self.depth.saturating_sub(count);
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Cursor {
    x: usize,
    y: usize,
    wrap: bool,
    style: Style,
    charset: usize,
    line_drawing: [bool; 4],
}

struct Screen {
    grid: Grid,
    graphics: Graphics,
    keyboard: KeyboardStack,
    cursor: Cursor,
    saved: Cursor,
    saved_origin: bool,
    top: usize,
    bottom: usize,
    cursor_visible: bool,
}

impl Screen {
    fn new(cols: usize, rows: usize, history: usize) -> Self {
        Self {
            grid: Grid::new(cols, rows, history),
            graphics: Graphics::default(),
            keyboard: KeyboardStack::default(),
            cursor: Cursor::default(),
            saved: Cursor::default(),
            saved_origin: false,
            top: 0,
            bottom: rows,
            cursor_visible: true,
        }
    }

    fn restore(&mut self) {
        self.cursor = self.saved;
        let cols = self.grid.cols;
        let rows = self.grid.rows;
        self.cursor.x = self.cursor.x.min(cols.saturating_sub(1));
        self.cursor.y = if self.saved_origin {
            self.cursor.y.clamp(self.top, self.bottom - 1)
        } else {
            self.cursor.y.min(rows.saturating_sub(1))
        };
        self.cursor.wrap = self.cursor.wrap && self.cursor.x == cols.saturating_sub(1);
    }

    fn reset(&mut self, cursor_visible: bool) {
        let cols = self.grid.cols;
        let rows = self.grid.rows;
        for y in 0..rows {
            self.grid.erase(y, 0, cols, Style::default());
        }
        self.grid.clear_history();
        self.grid.scroll_view(i32::MIN);
        self.graphics = Graphics::default();
        self.cursor = Cursor::default();
        self.saved = Cursor::default();
        self.saved_origin = false;
        self.top = 0;
        self.bottom = rows;
        self.cursor_visible = cursor_visible;
    }

    fn resize(&mut self, cols: usize, rows: usize, size: WindowSize, changed: bool) {
        let has_graphics = !self.graphics.is_empty();
        let shift = if changed {
            let cursor = (self.cursor.x, self.cursor.y);
            let (x, y, shift) = if has_graphics && self.graphics.has_absolute() {
                let ((x, y), shift) = self.grid.resize_fixed(cols, rows, cursor);
                (x, y, shift)
            } else {
                let old_history = has_graphics.then(|| self.grid.history_len());
                let (x, y) = self.grid.resize(cols, rows, cursor);
                let shift = old_history.map_or(0, |old| {
                    i32::try_from(self.grid.history_len() as i64 - old as i64).unwrap_or(0)
                });
                (x, y, shift)
            };
            // Pending wrap anchors the cursor after the mapped glyph.
            (self.cursor.x, self.cursor.wrap) = if self.cursor.wrap {
                self.grid.after_resize_glyph(x, y)
            } else {
                (x, false)
            };
            self.cursor.y = y;
            self.top = 0;
            self.bottom = rows;
            shift
        } else {
            0
        };
        if has_graphics {
            let history = self.grid.history_len();
            self.graphics.scroll(0, rows, shift, true, history, size);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Point {
    x: usize,
    y: usize,
}

impl Point {
    fn before(self, other: Point) -> bool {
        self.y < other.y || (self.y == other.y && self.x < other.x)
    }

    fn evict_row(self, evicted: usize) -> Point {
        if self.y < evicted {
            Point { x: 0, y: 0 }
        } else {
            Point {
                x: self.x,
                y: self.y - evicted,
            }
        }
    }
}

/// Selection points use absolute buffer rows (oldest history is 0, visible
/// start is `grid.view_start()`). While dragging, history eviction shifts and
/// clamps them; resizes, screen switches, and non-drag edits clear them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Selection {
    anchor: Point,
    end: Point,
    word: Option<WordSelection>,
}

/// A reported drag belongs to the TUI. Keep it separate from the highlighted
/// terminal selection so it cannot change rendering, scrolling or PRIMARY.
enum CopySelection {
    Local(String),
    ReportedPress(usize, usize),
    Reported(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WordSelection {
    initial: (Point, Point),
    target: (Point, Point),
}

impl Selection {
    fn contains(self, point: Point) -> bool {
        if self.end.before(self.anchor) {
            !point.before(self.end) && !self.anchor.before(point)
        } else {
            !point.before(self.anchor) && !self.end.before(point)
        }
    }

    fn ordered(self) -> (Point, Point) {
        if self.end.before(self.anchor) {
            (self.end, self.anchor)
        } else {
            (self.anchor, self.end)
        }
    }

    /// Shift absolute rows after `evicted` oldest buffer rows are removed.
    /// Each endpoint with an evicted row is clamped to the oldest remaining
    /// cell. Returns false when every selected row was evicted.
    fn evict_rows(&mut self, evicted: usize) -> bool {
        if evicted == 0 {
            return true;
        }
        if self.anchor.y.max(self.end.y) < evicted {
            return false;
        }
        self.anchor = self.anchor.evict_row(evicted);
        self.end = self.end.evict_row(evicted);
        if let Some(word) = self.word.as_mut() {
            word.initial = (
                word.initial.0.evict_row(evicted),
                word.initial.1.evict_row(evicted),
            );
            word.target = (
                word.target.0.evict_row(evicted),
                word.target.1.evict_row(evicted),
            );
        }
        true
    }
}

pub struct Terminal {
    pub size: WindowSize,
    pub mode: TermMode,
    pub colors: Colors,
    pub cursor_shape: CursorShape,
    pub cursor_blink: bool,
    pub accent: u32,
    pub modify_other_keys: u8,
    pub paste_events: bool,
    pub reverse: bool,
    pub title: Option<String>,
    normal: Screen,
    alternate: Screen,
    normal_shape: CursorShape,
    alt_shape: CursorShape,
    normal_blink: bool,
    alt_blink: bool,
    default_shape: CursorShape,
    default_blink: bool,
    defaults: Colors,
    color_overrides: [bool; 259],
    light_theme: bool,
    report_color_scheme: bool,
    parser: Parser,
    replies: Vec<u8>,
    tabs: Vec<bool>,
    wrap: bool,
    origin: bool,
    insert: bool,
    reverse_wrap: bool,
    report_size: bool,
    sync_deadline: Option<Instant>,
    last_printed: Option<char>,
    single_shift: Option<usize>,
    selection: Option<Selection>,
    selection_dragging: bool,
    copy_selection: Option<CopySelection>,
    url_mode: Option<url::UrlMode>,
    url_mode_revision: u64,
}

impl Terminal {
    pub fn new(size: WindowSize) -> Self {
        let cols = usize::from(size.num_cols).max(1);
        let rows = usize::from(size.num_lines).max(1);
        let tabs = (0..cols).map(|i| i % 8 == 0).collect();
        Self {
            size,
            mode: TermMode::default(),
            colors: [None; 259],
            cursor_shape: CursorShape::default(),
            cursor_blink: true,
            accent: 0x89b4fa,
            modify_other_keys: 1,
            paste_events: false,
            reverse: false,
            title: None,
            normal: Screen::new(cols, rows, NORMAL_HISTORY),
            alternate: Screen::new(cols, rows, ALTERNATE_HISTORY),
            normal_shape: CursorShape::default(),
            alt_shape: CursorShape::default(),
            normal_blink: true,
            alt_blink: true,
            default_shape: CursorShape::default(),
            default_blink: true,
            defaults: [None; 259],
            color_overrides: [false; 259],
            light_theme: false,
            report_color_scheme: false,
            parser: Parser::default(),
            replies: Vec::new(),
            tabs,
            wrap: true,
            origin: false,
            insert: false,
            reverse_wrap: false,
            report_size: false,
            sync_deadline: None,
            last_printed: None,
            single_shift: None,
            selection: None,
            selection_dragging: false,
            copy_selection: None,
            url_mode: None,
            url_mode_revision: 0,
        }
    }

    pub fn configure(
        &mut self,
        config: &crate::config::Config,
        scheme: crate::config::ColorScheme,
    ) {
        let resolved = config.resolve_theme(scheme);
        self.defaults = crate::palette::defaults_for(resolved);
        self.colors = self.defaults;
        self.color_overrides = [false; 259];
        self.accent = resolved.accent;
        self.default_shape = config.cursor.shape;
        self.default_blink = config.cursor.blink;
        self.light_theme = resolved.is_light();
        self.normal_shape = self.default_shape;
        self.alt_shape = self.default_shape;
        self.normal_blink = self.default_blink;
        self.alt_blink = self.default_blink;
        self.cursor_shape = self.default_shape;
        self.cursor_blink = self.default_blink;
        self.normal.graphics.recolor(&self.colors);
        self.alternate.graphics.recolor(&self.colors);
    }

    /// Update the active theme palette at runtime while preserving any active
    /// OSC 4/10/11/12 color overrides until the application resets them.
    pub fn apply_theme(&mut self, resolved: crate::config::ResolvedTheme) -> bool {
        let new_defaults = crate::palette::defaults_for(resolved);
        let new_light = resolved.is_light();
        let defaults_changed = self.defaults != new_defaults;
        let scheme_changed = self.light_theme != new_light;
        let accent_changed = self.accent != resolved.accent;

        let mut colors_changed = false;
        for (slot, (&overridden, &next)) in self
            .color_overrides
            .iter()
            .zip(new_defaults.iter())
            .enumerate()
        {
            if !overridden && self.colors[slot] != next {
                self.colors[slot] = next;
                colors_changed = true;
            }
        }

        self.defaults = new_defaults;
        self.accent = resolved.accent;
        self.light_theme = new_light;

        if colors_changed {
            self.normal.graphics.recolor(&self.colors);
            self.alternate.graphics.recolor(&self.colors);
        }
        if (defaults_changed || scheme_changed) && self.report_color_scheme {
            self.report_color_scheme_reply();
        }
        colors_changed || accent_changed || scheme_changed
    }

    fn report_color_scheme_reply(&mut self) {
        let text = format!("\x1b[?997;{}n", if self.light_theme { 2 } else { 1 });
        self.reply(&text);
    }

    fn using_alt(&self) -> bool {
        self.mode.contains(TermMode::ALT_SCREEN)
    }

    fn screen(&self) -> &Screen {
        if self.using_alt() {
            &self.alternate
        } else {
            &self.normal
        }
    }

    fn screen_mut(&mut self) -> &mut Screen {
        if self.using_alt() {
            &mut self.alternate
        } else {
            &mut self.normal
        }
    }

    pub fn graphics(&self) -> &Graphics {
        &self.screen().graphics
    }

    pub fn graphics_mut(&mut self) -> &mut Graphics {
        &mut self.screen_mut().graphics
    }

    pub fn view(&self) -> usize {
        self.screen().grid.view()
    }

    pub fn keyboard_flags(&self) -> u8 {
        self.screen().keyboard.current
    }

    /// A mouse-reporting TUI such as xh can copy off-screen text itself.
    /// Shift selections and their saved text still belong to xt.
    pub(crate) fn forwards_copy_shortcut(&self) -> bool {
        self.mode.contains(TermMode::ALT_SCREEN)
            && self
                .mode
                .intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION)
            && self.mode.contains(TermMode::SGR_MOUSE)
            && self.paste_events
            && self.keyboard_flags() & 1 != 0
            && self.selection.is_none()
            && !matches!(self.copy_selection, Some(CopySelection::Local(_)))
    }

    /// While set, keep parsing output but leave the last complete frame on screen.
    pub fn sync_deadline(&self) -> Option<Instant> {
        self.sync_deadline
    }

    pub fn expire_sync(&mut self, now: Instant) -> bool {
        self.sync_deadline
            .take_if(|deadline| *deadline <= now)
            .is_some()
    }

    #[cfg(test)]
    pub fn feed(&mut self, bytes: &[u8]) {
        self.feed_with_clipboard(bytes, true, |_, _| {});
    }

    pub fn feed_with_clipboard(
        &mut self,
        bytes: &[u8],
        focused: bool,
        mut handler: impl FnMut(ClipboardEvent<'_>, &mut Vec<u8>),
    ) {
        // Move the parser out so the event closure can borrow `self` mutably.
        let mut parser = std::mem::take(&mut self.parser);
        parser.advance(bytes, |event| {
            self.handle_event(event, focused, &mut handler)
        });
        self.parser = parser;
    }

    fn handle_event(
        &mut self,
        event: Event<'_>,
        focused: bool,
        handler: &mut ClipboardHandler<'_>,
    ) {
        match event {
            Event::Ascii(bytes) => self.print_ascii(bytes),
            Event::AsciiLine(bytes) => self.print_ascii_line(bytes),
            Event::Wide(chars) => self.print_wide(chars),
            Event::Unicode(chars) => self.print_unicode(chars),
            Event::Print(ch) => self.print_char(ch),
            Event::Control(byte) => self.control(byte),
            Event::Escape {
                intermediate,
                final_byte,
            } => self.escape(intermediate, final_byte, handler),
            Event::Csi { params, final_byte } => self.csi(params, final_byte, handler),
            Event::Osc(data) => self.osc(data, focused, handler),
            Event::Graphics(apc) => self.graphics_apc(apc),
            Event::CancelGraphics => self.screen_mut().graphics.cancel(),
            Event::RequestStatus(request) => self.request_status(request),
        }
    }

    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.replies)
    }

    fn reply(&mut self, text: &str) {
        self.replies.extend_from_slice(text.as_bytes());
    }

    pub fn resize(&mut self, size: WindowSize) {
        let cols = usize::from(size.num_cols).max(1);
        let rows = usize::from(size.num_lines).max(1);
        let old_cols = self.normal.grid.cols;
        let old_rows = self.normal.grid.rows;
        let changed = cols != old_cols || rows != old_rows;
        if changed {
            if cols != old_cols {
                let old = self.tabs.len();
                self.tabs.resize(cols, false);
                if cols > old {
                    for (i, tab) in self.tabs.iter_mut().enumerate().skip(old) {
                        *tab = i % 8 == 0;
                    }
                }
            }
            self.clear_selection();
        }
        self.normal.resize(cols, rows, size, changed);
        self.alternate.resize(cols, rows, size, changed);
        self.size = size;
        if self.report_size {
            self.report_size_reply();
        }
    }

    pub fn row(&self, y: usize) -> &Row {
        self.screen().grid.row(y)
    }

    pub fn row_stamp(&self, y: usize) -> Option<u64> {
        self.screen().grid.row_stamp(y)
    }

    pub fn cursor(&self) -> Option<(usize, usize)> {
        let screen = self.screen();
        if !screen.cursor_visible {
            return None;
        }
        let x = screen.cursor.x;
        let y = screen.cursor.y.checked_add(screen.grid.view())?;
        if x >= screen.grid.cols || y >= screen.grid.rows {
            return None;
        }
        Some((x, y))
    }

    /// Live-screen cursor cell used as the IME preedit anchor, independent of
    /// cursor visibility; scrollback has no preedit anchor.
    pub fn ime_anchor(&self) -> Option<(usize, usize)> {
        let screen = self.screen();
        if screen.grid.view() != 0 {
            return None;
        }
        let x = screen.cursor.x;
        let y = screen.cursor.y;
        (x < screen.grid.cols && y < screen.grid.rows).then_some((x, y))
    }

    pub fn scroll(&mut self, delta: i32) {
        if delta == 0 {
            return;
        }
        let before = self.screen().grid.view();
        self.screen_mut().grid.scroll_view(delta);
        if self.screen().grid.view() != before {
            self.clear_selection_on_change();
        }
    }

    pub fn start_selection(&mut self, x: usize, y: usize) {
        self.copy_selection = None;
        let point = self.selection_point(x, y);
        self.selection = Some(Selection {
            anchor: point,
            end: point,
            word: None,
        });
    }

    pub(crate) fn start_word_selection(&mut self, x: usize, y: usize) {
        self.copy_selection = None;
        let point = self.selection_point(x, y);
        let Some(range) = selection::word_unit(&self.screen().grid, point) else {
            self.clear_selection();
            return;
        };
        self.selection = Some(Selection {
            anchor: range.0,
            end: range.1,
            word: Some(WordSelection {
                initial: range,
                target: range,
            }),
        });
    }

    pub fn update_selection(&mut self, x: usize, y: usize) {
        self.copy_selection = None;
        let point = self.selection_point(x, y);
        let Some(selection) = self.selection else {
            self.selection = Some(Selection {
                anchor: point,
                end: point,
                word: None,
            });
            return;
        };
        let Some(word) = selection.word else {
            self.selection = Some(Selection {
                anchor: selection.anchor,
                end: point,
                word: None,
            });
            return;
        };
        let target = if selection::point_in_range(point, word.initial) {
            word.initial
        } else if selection::point_in_range(point, word.target) {
            word.target
        } else {
            selection::word_unit(&self.screen().grid, point).unwrap_or((point, point))
        };
        let (anchor, end) = selection::union_ranges(word.initial, target);
        self.selection = Some(Selection {
            anchor,
            end,
            word: Some(WordSelection {
                initial: word.initial,
                target,
            }),
        });
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
        self.selection_dragging = false;
        self.copy_selection = None;
        self.clear_url_mode();
    }

    #[inline]
    fn clear_url_mode(&mut self) {
        if self.url_mode.take().is_some() {
            self.url_mode_revision = self.url_mode_revision.wrapping_add(1);
        }
    }

    pub(crate) fn set_selection_dragging(&mut self, dragging: bool) {
        self.selection_dragging = dragging;
    }

    #[inline]
    fn clear_selection_on_change(&mut self) {
        self.clear_url_mode();
        if self.selection.is_some() {
            self.selection_changed();
        }
    }

    #[cold]
    fn selection_changed(&mut self) {
        if !self.selection_dragging {
            self.selection = None;
        } else if let Some(word) = self
            .selection
            .as_mut()
            .and_then(|selection| selection.word.as_mut())
        {
            word.target = word.initial;
        }
    }

    pub fn selection_bounds(&self) -> Option<(usize, usize, usize, usize)> {
        let selection = self.selection?;
        let grid = &self.screen().grid;
        if grid.cols == 0 || grid.rows == 0 {
            return None;
        }
        let top = grid.view_start();
        let visible_end = top.saturating_add(grid.rows);
        let (first, last) = selection.ordered();
        if last.y < top || first.y >= visible_end {
            return None;
        }
        let (x0, y0) = if first.y < top {
            (0, 0)
        } else {
            (first.x.min(grid.cols - 1), first.y - top)
        };
        let (x1, y1) = if last.y >= visible_end {
            (grid.cols - 1, grid.rows - 1)
        } else {
            (last.x.min(grid.cols - 1), last.y - top)
        };
        Some((x0, y0, x1, y1))
    }

    pub fn selected(&self, x: usize, y: usize) -> bool {
        let Some(selection) = self.selection else {
            return false;
        };
        let grid = &self.screen().grid;
        if x >= grid.cols || y >= grid.rows {
            return false;
        }
        let top = grid.view_start();
        let point = Point {
            x,
            y: top.saturating_add(y),
        };
        selection.contains(point)
    }

    /// A TUI repaint can invalidate the highlight between mouse release and Copy.
    pub(crate) fn remember_selection(&mut self, text: &str) {
        self.copy_selection = Some(CopySelection::Local(text.to_owned()));
    }

    pub(crate) fn start_reported_selection(&mut self, x: usize, y: usize) {
        self.copy_selection = Some(CopySelection::ReportedPress(x, y));
    }

    pub(crate) fn finish_reported_selection(&mut self, x: usize, y: usize) {
        let Some(CopySelection::ReportedPress(col, row)) = self.copy_selection else {
            return;
        };
        self.copy_selection = None;
        if (x, y) == (col, row) {
            return;
        }
        // Snapshot visible cells at release in case the TUI does not send OSC 52.
        let range = Selection {
            anchor: self.selection_point(col, row),
            end: self.selection_point(x, y),
            word: None,
        };
        self.copy_selection = Some(CopySelection::Reported(self.text_in_selection(range)));
    }

    pub(crate) fn copy_selection_text(&self) -> Option<String> {
        match &self.copy_selection {
            Some(CopySelection::Local(text) | CopySelection::Reported(text)) => {
                (!text.is_empty()).then(|| text.clone())
            }
            _ => self.selection_text(),
        }
    }

    pub fn selection_text(&self) -> Option<String> {
        self.selection.map(|range| self.text_in_selection(range))
    }

    fn text_in_selection(&self, selection: Selection) -> String {
        let (first, last) = selection.ordered();
        let grid = &self.screen().grid;
        let rows = grid.rows;
        let total = grid.history_len().saturating_add(rows);
        if total == 0 || first.y >= total {
            return String::new();
        }
        let last_y = last.y.min(total - 1);
        let mut scratch = Row::default();
        let mut text = String::new();
        for y in first.y..=last_y {
            let row = grid.absolute_row(y, &mut scratch);
            let len = row.cells.len();
            let mut start = if y == first.y { first.x } else { 0 }.min(len);
            let mut end = if y == last.y {
                last.x.saturating_add(1)
            } else {
                grid.wrapped_width(y, row)
            }
            .min(len);
            if start >= end {
                if y < last_y && !row.wrapped {
                    text.push('\n');
                }
                continue;
            }
            if row.cells[start].width == 0 && start > 0 {
                start -= 1;
            }
            let hard = !row.wrapped || y == last.y;
            if hard {
                while end > start {
                    let cell = &row.cells[end - 1];
                    if cell.width != 0 && (cell.ch != ' ' || !cell.extra.is_empty()) {
                        break;
                    }
                    end -= 1;
                }
            }
            for cell in &row.cells[start..end] {
                if cell.width == 0 {
                    continue;
                }
                text.push(cell.ch);
                text.push_str(&cell.extra);
            }
            if hard && y < last_y {
                text.push('\n');
            }
        }
        text
    }

    pub(crate) fn can_scroll_selection(&self, delta: i32) -> bool {
        if delta == 0 || self.selection.is_none() || self.using_alt() {
            return false;
        }
        let grid = &self.screen().grid;
        if delta > 0 {
            grid.view() < grid.history_len()
        } else {
            grid.view() > 0
        }
    }

    pub(crate) fn scroll_selection(&mut self, delta: i32, x: usize, y: usize) -> bool {
        if !self.can_scroll_selection(delta) {
            return false;
        }
        self.screen_mut().grid.scroll_view(delta);
        self.clear_url_mode();
        self.update_selection(x, y);
        true
    }

    fn selection_point(&self, x: usize, y: usize) -> Point {
        let grid = &self.screen().grid;
        let top = grid.view_start();
        Point {
            x: x.min(grid.cols.saturating_sub(1)),
            y: top.saturating_add(y.min(grid.rows.saturating_sub(1))),
        }
    }

    fn scroll_region(&mut self, top: usize, bottom: usize, delta: i64) {
        if delta == 0 {
            return;
        }
        self.clear_url_mode();
        let (rows, bg) = {
            let screen = self.screen();
            (screen.grid.rows, screen.cursor.style.bg)
        };
        let top = top.min(rows);
        let bottom = bottom.min(rows);
        if top >= bottom {
            return;
        }
        let count = delta.unsigned_abs().min((bottom - top) as u64) as i32;
        let signed = if delta < 0 { -count } else { count };
        let style = Style {
            bg,
            ..Style::default()
        };
        let size = self.size;
        let full = top == 0 && bottom == rows && signed > 0;
        let old_view = self.screen().grid.view();
        let old_history = self.screen().grid.history_len();
        {
            let screen = self.screen_mut();
            screen.grid.scroll(top, bottom, signed, style);
            if !screen.graphics.is_empty() {
                let history = screen.grid.history_len();
                screen
                    .graphics
                    .scroll(top, bottom, signed, full, history, size);
            }
        }
        if self.selection.is_some() {
            self.selection_after_scroll(old_history, old_view, if full { count } else { 0 });
        }
    }

    #[cold]
    fn selection_after_scroll(&mut self, old_history: usize, old_view: usize, history_delta: i32) {
        if !self.selection_dragging {
            self.selection = None;
            return;
        }
        let new_history = self.screen().grid.history_len();
        if history_delta == 0 || self.using_alt() || new_history == 0 {
            self.selection_changed();
            return;
        }
        if old_view == 0 {
            self.screen_mut().grid.scroll_view(history_delta);
        }
        let evicted = old_history
            .saturating_add(history_delta as usize)
            .saturating_sub(new_history);
        if evicted > 0
            && !self
                .selection
                .as_mut()
                .is_some_and(|selection| selection.evict_rows(evicted))
        {
            self.clear_selection();
        }
    }

    fn advance(&mut self, n: usize) {
        let (extra, top, bottom, scrolls) = {
            let screen = self.screen_mut();
            screen.cursor.wrap = false;
            let rows = screen.grid.rows;
            let bottom = screen.bottom.min(rows);
            let y = screen.cursor.y;
            let end = if y < bottom { bottom } else { rows };
            let target = y.saturating_add(n);
            let extra = target.saturating_add(1).saturating_sub(end);
            screen.cursor.y = target.min(end.saturating_sub(1));
            (extra, screen.top, bottom, end == bottom)
        };
        if scrolls && extra != 0 {
            let amount = i64::try_from(extra).unwrap_or(i64::MAX);
            self.scroll_region(top, bottom, amount);
        }
    }

    fn tabulate(&mut self, forward: bool, n: usize) {
        let cols = self.screen().grid.cols;
        let mut x = self.screen().cursor.x;
        let mut count = n;
        while count != 0 {
            if forward {
                if x + 1 >= cols {
                    break;
                }
                x += 1;
            } else {
                if x == 0 {
                    break;
                }
                x -= 1;
            }
            if self.tabs.get(x).copied().unwrap_or(false) {
                count -= 1;
            }
        }
        self.screen_mut().cursor.x = x;
    }

    fn control(&mut self, byte: u8) {
        match byte {
            7 => {}
            8 => {
                let reverse_wrap = self.reverse_wrap;
                let screen = self.screen_mut();
                let cols = screen.grid.cols;
                if screen.cursor.wrap {
                    screen.cursor.wrap = false;
                } else if screen.cursor.x == 0 && reverse_wrap && screen.cursor.y > screen.top {
                    screen.cursor.y -= 1;
                    screen.cursor.x = cols - 1;
                } else {
                    screen.cursor.x = screen.cursor.x.saturating_sub(1);
                }
            }
            9 => self.tabulate(true, 1),
            10..=12 => {
                self.hard_line_break();
                if self.mode.contains(TermMode::LINE_FEED_NEW_LINE) {
                    self.screen_mut().cursor.x = 0;
                }
            }
            13 => {
                let screen = self.screen_mut();
                screen.cursor.x = 0;
                screen.cursor.wrap = false;
            }
            14 => self.screen_mut().cursor.charset = 1,
            15 => self.screen_mut().cursor.charset = 0,
            _ => {}
        }
    }

    fn print_char(&mut self, input: char) {
        let single_shift = self.single_shift;
        let cursor = &self.screen().cursor;
        let slot = single_shift.unwrap_or(cursor.charset);
        let line_drawing = cursor.line_drawing.get(slot).copied().unwrap_or(false);
        let ch = if line_drawing && ('_'..='~').contains(&input) {
            let index = (input as u32 - '_' as u32) as usize;
            DEC_GRAPHICS[index]
        } else {
            input
        };
        let width = cell_width(ch);
        self.write_scalar(ch, width);
    }

    fn ascii_special(&self, cursor: &Cursor) -> bool {
        self.insert
            || self.single_shift.is_some()
            || cursor
                .line_drawing
                .get(cursor.charset)
                .copied()
                .unwrap_or(false)
    }

    fn wrap_line(&mut self) {
        let y = self.screen().cursor.y;
        self.screen_mut().grid.mark_wrapped(y);
        self.screen_mut().cursor.x = 0;
        self.advance(1);
    }

    #[inline]
    fn hard_line_break(&mut self) {
        let y = self.screen().cursor.y;
        if self.screen_mut().grid.clear_wrapped(y) {
            self.clear_url_mode();
        }
        self.advance(1);
    }

    fn print_ascii(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let cursor = &self.screen().cursor;
        let special = self.ascii_special(cursor);
        if special {
            for &byte in bytes {
                self.print_char(byte as char);
            }
            return;
        }
        self.last_printed = bytes.last().map(|&byte| byte as char);
        let cols = self.screen().grid.cols;
        let style = self.screen().cursor.style;
        let mut rest = bytes;
        while !rest.is_empty() {
            let (y, x, wrap) = {
                let cursor = &self.screen().cursor;
                (cursor.y, cursor.x, cursor.wrap)
            };
            let mut y = y;
            let mut x = x;
            if wrap {
                self.wrap_line();
                y = self.screen().cursor.y;
                x = 0;
            }
            let count = rest.len().min(cols.saturating_sub(x));
            self.screen_mut()
                .grid
                .write_ascii(y, x, &rest[..count], style);
            rest = &rest[count..];
            let end_x = x + count;
            if end_x == cols {
                let wrap_mode = self.wrap;
                self.screen_mut().cursor.x = cols - 1;
                self.screen_mut().cursor.wrap = wrap_mode;
                if !wrap_mode {
                    if let Some(&last) = rest.last() {
                        self.screen_mut()
                            .grid
                            .write_ascii(y, cols - 1, &[last], style);
                    }
                    break;
                }
            } else {
                self.screen_mut().cursor.x = end_x;
                self.screen_mut().cursor.wrap = false;
            }
        }
        self.clear_selection_on_change();
    }

    fn print_ascii_line(&mut self, bytes: &[u8]) {
        let fast = {
            let screen = self.screen();
            let cursor = &screen.cursor;
            !bytes.is_empty()
                && !cursor.wrap
                && cursor.charset == 0
                && !self.ascii_special(cursor)
                && bytes.len() <= screen.grid.cols.saturating_sub(cursor.x)
        };
        if fast {
            {
                let screen = self.screen_mut();
                let (y, x, style) = (screen.cursor.y, screen.cursor.x, screen.cursor.style);
                screen.grid.write_ascii(y, x, bytes, style);
            }
            self.last_printed = bytes.last().map(|&byte| byte as char);
            self.clear_selection_on_change();
        } else {
            self.print_ascii(bytes);
        }
        self.screen_mut().cursor.x = 0;
        self.hard_line_break();
    }

    fn wide_batch_capacity(&self) -> usize {
        if self.insert || self.single_shift.is_some() {
            return 0;
        }
        let screen = self.screen();
        if screen.cursor.wrap {
            return 0;
        }
        (screen.grid.cols.saturating_sub(screen.cursor.x) / 2).min(WIDE_BATCH)
    }

    fn print_unicode(&mut self, mut chars: &[char]) {
        while !chars.is_empty() {
            if wide_two(chars[0] as u32) {
                let count = chars.iter().take_while(|&&ch| wide_two(ch as u32)).count();
                self.print_wide(&chars[..count]);
                chars = &chars[count..];
            } else {
                self.print_char(chars[0]);
                chars = &chars[1..];
            }
        }
    }

    fn print_wide(&mut self, mut chars: &[char]) {
        while !chars.is_empty() {
            let limit = self.wide_batch_capacity();
            if limit > 0 {
                let count = chars.len().min(limit);
                self.write_wide_run(&chars[..count]);
                chars = &chars[count..];
            } else if !self.insert
                && self.single_shift.is_none()
                && self.wrap
                && self.screen().grid.cols >= 2
            {
                self.wrap_line();
            } else {
                self.print_char(chars[0]);
                chars = &chars[1..];
            }
        }
    }

    fn write_wide_run(&mut self, chars: &[char]) {
        if chars.is_empty() {
            return;
        }
        let (cols, x, y, style) = {
            let screen = self.screen();
            (
                screen.grid.cols,
                screen.cursor.x,
                screen.cursor.y,
                screen.cursor.style,
            )
        };
        self.screen_mut().grid.write_wide(y, x, chars, style);
        self.clear_selection_on_change();
        let wrap = self.wrap;
        let cursor = &mut self.screen_mut().cursor;
        cursor.x = x + chars.len() * 2;
        cursor.wrap = cursor.x == cols && wrap;
        cursor.x = cursor.x.min(cols - 1);
        self.last_printed = chars.last().copied();
    }

    fn write_scalar(&mut self, ch: char, width: u8) {
        self.single_shift = None;
        let cols = self.screen().grid.cols;
        let cursor = &self.screen().cursor;
        let cur_x = cursor.x;
        let cur_y = cursor.y;
        let cur_wrap = cursor.wrap;

        if width == 0 || (ch as u32) >= 0x1f000 {
            if cur_x > 0 || cur_wrap {
                let end = if cur_wrap { cur_x + 1 } else { cur_x };
                let previous = self.screen().grid.previous_glyph(cur_y, end);
                let cp = ch as u32;
                if let Some((x, prev_ch, extra)) = previous
                    && (width == 0
                        || extra.ends_with_zwj()
                        || (0x1f3fb..=0x1f3ff).contains(&cp)
                        || ((0x1f1e6..=0x1f1ff).contains(&cp)
                            && (0x1f1e6..=0x1f1ff).contains(&(prev_ch as u32))
                            && extra.is_empty()))
                {
                    if !extra.is_full() {
                        self.screen_mut().grid.append_extra(cur_y, x, ch);
                        self.clear_selection_on_change();
                    }
                    return;
                }
            }
            if width == 0 {
                return;
            }
        }

        self.last_printed = Some(ch);
        let cell_width = if width == 2 && cols > 1 { 2usize } else { 1 };
        let style = self.screen().cursor.style;
        let mut x = cur_x;
        if cur_wrap || x + cell_width > cols {
            if self.wrap {
                self.wrap_line();
                x = 0;
            } else {
                x = x.min(cols - cell_width);
                self.screen_mut().cursor.x = x;
            }
        }
        let y = self.screen().cursor.y;
        if self.insert {
            let insert_style = Style {
                bg: style.bg,
                ..Style::default()
            };
            self.screen_mut()
                .grid
                .insert(y, x, cell_width, insert_style);
        }
        self.screen_mut()
            .grid
            .put(y, x, ch, cell_width as u8, style);
        self.clear_selection_on_change();
        let wrap = self.wrap;
        let cursor = &mut self.screen_mut().cursor;
        cursor.x = x + cell_width;
        cursor.wrap = cursor.x == cols && wrap;
        cursor.x = cursor.x.min(cols - 1);
    }

    fn reset(&mut self, hard: bool, handler: &mut ClipboardHandler<'_>) {
        self.paste_events = false;
        handler(ClipboardEvent::Paste(None, false), &mut self.replies);
        let keep_alt = !hard && self.using_alt();
        self.mode = TermMode::default();
        if keep_alt {
            self.mode.insert(TermMode::ALT_SCREEN);
        }
        self.wrap = true;
        self.origin = false;
        self.insert = false;
        self.reverse_wrap = false;
        self.reverse = false;
        self.report_size = false;
        self.report_color_scheme = false;
        self.sync_deadline = None;
        self.modify_other_keys = 1;
        self.normal.keyboard = KeyboardStack::default();
        self.alternate.keyboard = KeyboardStack::default();
        self.cursor_shape = self.default_shape;
        self.cursor_blink = self.default_blink;
        self.last_printed = None;
        self.single_shift = None;
        if hard {
            self.title = None;
            self.colors = self.defaults;
            self.color_overrides = [false; 259];
            self.clear_selection();
            let cols = self.normal.grid.cols;
            self.tabs = (0..cols).map(|i| i % 8 == 0).collect();
            self.normal.reset(true);
            self.alternate.reset(true);
            self.normal_shape = self.default_shape;
            self.alt_shape = self.default_shape;
            self.normal_blink = self.default_blink;
            self.alt_blink = self.default_blink;
        } else {
            if keep_alt {
                self.alt_shape = self.default_shape;
                self.alt_blink = self.default_blink;
            } else {
                self.normal_shape = self.default_shape;
                self.normal_blink = self.default_blink;
            }
            let rows = self.screen().grid.rows;
            let screen = self.screen_mut();
            screen.cursor_visible = true;
            screen.top = 0;
            screen.bottom = rows;
            screen.cursor.style = Style::default();
            screen.cursor.wrap = false;
            screen.saved = Cursor::default();
            screen.saved_origin = false;
        }
    }

    fn save_cursor(&mut self) {
        let origin = self.origin;
        let screen = self.screen_mut();
        screen.saved = screen.cursor;
        screen.saved_origin = origin;
    }

    fn restore_cursor(&mut self) {
        self.origin = self.screen().saved_origin;
        self.screen_mut().restore();
    }

    fn escape(&mut self, intermediate: u8, final_byte: u8, handler: &mut ClipboardHandler<'_>) {
        if intermediate != 0 {
            if (b'('..=b'+').contains(&intermediate) {
                let slot = usize::from(intermediate - b'(');
                self.screen_mut().cursor.line_drawing[slot] = final_byte == b'0';
            } else if intermediate == b'#' && final_byte == b'8' {
                let cols = self.screen().grid.cols;
                let rows = self.screen().grid.rows;
                for y in 0..rows {
                    self.screen_mut().grid.erase(y, 0, cols, Style::default());
                    for x in 0..cols {
                        self.screen_mut().grid.put(y, x, 'E', 1, Style::default());
                    }
                }
                self.clear_selection_on_change();
            }
            return;
        }
        match final_byte {
            b'7' => self.save_cursor(),
            b'8' => self.restore_cursor(),
            b'c' => self.reset(true, handler),
            b'D' | b'E' => {
                self.hard_line_break();
                if final_byte == b'E' {
                    self.screen_mut().cursor.x = 0;
                }
            }
            b'M' => {
                let (top, y) = {
                    let screen = self.screen_mut();
                    screen.cursor.wrap = false;
                    (screen.top, screen.cursor.y)
                };
                if y == top {
                    let bottom = self.screen().bottom;
                    self.scroll_region(top, bottom, -1);
                } else {
                    let screen = self.screen_mut();
                    screen.cursor.y = screen.cursor.y.saturating_sub(1);
                }
            }
            b'H' => {
                let x = self.screen().cursor.x;
                if let Some(tab) = self.tabs.get_mut(x) {
                    *tab = true;
                }
            }
            b'N' => self.single_shift = Some(2),
            b'O' => self.single_shift = Some(3),
            b'=' => self.set_flag(TermMode::APP_KEYPAD, true),
            b'>' => self.set_flag(TermMode::APP_KEYPAD, false),
            b'Z' => self.reply("\x1b[?62;22c"),
            _ => {}
        }
    }

    fn csi(&mut self, params: &[u8], final_byte: u8, handler: &mut ClipboardHandler<'_>) {
        let mut data = params;
        let prefix = match data.first() {
            Some(&byte @ b'<'..=b'?') => {
                data = &data[1..];
                byte
            }
            _ => 0,
        };
        let intermediate = match data.last() {
            Some(&byte) if byte < b'0' => {
                data = &data[..data.len() - 1];
                byte
            }
            _ => 0,
        };

        if final_byte == b'm' && prefix == 0 && intermediate == 0 {
            attributes::sgr(&mut self.screen_mut().cursor.style, data);
            return;
        }

        let mut values = [0usize; 32];
        let mut len = 0usize;
        for part in data.split(|&byte| byte == b';') {
            if len == values.len() {
                return;
            }
            if !part.is_empty() {
                let Ok(text) = std::str::from_utf8(part) else {
                    return;
                };
                let Ok(value) = text.parse::<u32>() else {
                    return;
                };
                values[len] = value as usize;
            }
            len += 1;
        }
        let first = values[0];
        let n = first.max(1);
        let private = prefix == b'?';
        let cols = self.screen().grid.cols;
        let rows = self.screen().grid.rows;

        if intermediate != 0 {
            if intermediate == b'$' && final_byte == b'p' {
                let status = match self.get_mode(private, first) {
                    Some(true) => 1,
                    Some(false) => 2,
                    None => 0,
                };
                let text = format!(
                    "\x1b[{}{};{}$y",
                    if private { "?" } else { "" },
                    first,
                    status
                );
                self.reply(&text);
            } else if intermediate == b' ' && final_byte == b'q' && first <= 6 {
                let shape = match first {
                    0 => self.default_shape,
                    3 | 4 => CursorShape::Underline,
                    5 | 6 => CursorShape::Beam,
                    _ => CursorShape::Block,
                };
                let blink = if first == 0 {
                    self.default_blink
                } else {
                    first % 2 == 1
                };
                self.set_cursor_shape(shape);
                self.set_cursor_blink(blink);
            } else if intermediate == b'!' && final_byte == b'p' {
                self.reset(false, handler);
            }
            return;
        }

        if final_byte == b'c' {
            if first != 0 {
                return;
            }
            match prefix {
                0 => self.reply("\x1b[?62;22c"),
                b'>' => self.reply("\x1b[>1;100;0c"),
                _ => {}
            }
            return;
        }
        if prefix == b'>' && final_byte == b'q' {
            let text = format!("\x1bP>|xt({})\x1b\\", env!("CARGO_PKG_VERSION"));
            self.reply(&text);
            return;
        }
        if final_byte == b'u' && prefix != 0 {
            let flags = (first & 0x1f) as u8;
            match prefix {
                b'?' => {
                    if data.is_empty() {
                        let current = self.screen().keyboard.current;
                        let text = format!("\x1b[?{current}u");
                        self.reply(&text);
                    }
                }
                b'>' => {
                    if len == 1 {
                        self.screen_mut().keyboard.push(flags);
                    }
                }
                b'<' => {
                    if len == 1 {
                        self.screen_mut().keyboard.pop(n);
                    }
                }
                b'=' if len <= 2 => {
                    let keyboard = &mut self.screen_mut().keyboard;
                    match if len == 1 { 1 } else { values[1] } {
                        1 => keyboard.current = flags,
                        2 => keyboard.current |= flags,
                        3 => keyboard.current &= !flags,
                        _ => {}
                    }
                }
                _ => {}
            }
            return;
        }
        if first == 4 && prefix == b'?' && final_byte == b'm' {
            let text = format!("\x1b[>4;{}m", self.modify_other_keys);
            self.reply(&text);
            return;
        }
        if first == 4 && prefix == b'>' {
            if final_byte == b'm' && len <= 2 && values[1] <= 2 {
                self.modify_other_keys = if len == 1 { 1 } else { values[1] as u8 };
            }
            if final_byte == b'n' {
                self.modify_other_keys = 1;
            }
            return;
        }
        if prefix != 0 && !private {
            return;
        }
        if final_byte == b'h' || final_byte == b'l' {
            for &mode in &values[..len] {
                self.set_mode(private, mode, final_byte == b'h', handler);
            }
            return;
        }
        if final_byte == b'n' {
            if first == 5 && !private {
                self.reply("\x1b[0n");
            }
            if first == 6 {
                let screen = self.screen();
                let mut row = screen.cursor.y.saturating_add(1);
                if self.origin {
                    row = row.saturating_sub(screen.top);
                }
                let col = screen.cursor.x.saturating_add(1);
                let text = format!("\x1b[{}{};{}R", if private { "?" } else { "" }, row, col);
                self.reply(&text);
            }
            if first == 996 && private {
                self.report_color_scheme_reply();
            }
            return;
        }
        if private {
            return;
        }

        let (top, bottom, y_min, y_max, cur_x, cur_y, bg) = {
            let screen = self.screen();
            let top = if self.origin { screen.top } else { 0 };
            let bottom = if self.origin { screen.bottom } else { rows };
            let y_min = if screen.cursor.y >= screen.top {
                screen.top
            } else {
                0
            };
            let y_max = if screen.cursor.y < screen.bottom {
                screen.bottom
            } else {
                rows
            };
            (
                top,
                bottom,
                y_min,
                y_max,
                screen.cursor.x,
                screen.cursor.y,
                screen.cursor.style.bg,
            )
        };
        let style = Style {
            bg,
            ..Style::default()
        };

        match final_byte {
            b'A' | b'F' => {
                let screen = self.screen_mut();
                screen.cursor.y = screen.cursor.y.saturating_sub(n).max(y_min);
            }
            b'B' | b'e' | b'E' => {
                let screen = self.screen_mut();
                screen.cursor.y = screen
                    .cursor
                    .y
                    .saturating_add(n)
                    .min(y_max.saturating_sub(1));
            }
            b'C' | b'a' => {
                let screen = self.screen_mut();
                screen.cursor.x = screen
                    .cursor
                    .x
                    .saturating_add(n)
                    .min(cols.saturating_sub(1));
            }
            b'D' => {
                let screen = self.screen_mut();
                screen.cursor.x = screen.cursor.x.saturating_sub(n);
            }
            b'H' | b'f' => {
                let y = top
                    .saturating_add(n)
                    .saturating_sub(1)
                    .min(bottom.saturating_sub(1));
                let x = values[1].saturating_sub(1).min(cols.saturating_sub(1));
                let screen = self.screen_mut();
                screen.cursor.x = x;
                screen.cursor.y = y;
            }
            b'G' | b'`' => {
                let screen = self.screen_mut();
                screen.cursor.x = n.saturating_sub(1).min(cols.saturating_sub(1));
            }
            b'd' => {
                let screen = self.screen_mut();
                screen.cursor.y = top
                    .saturating_add(n)
                    .saturating_sub(1)
                    .min(bottom.saturating_sub(1));
            }
            b'I' | b'Z' => self.tabulate(final_byte == b'I', n),
            b'g' => {
                if first == 0 {
                    if let Some(tab) = self.tabs.get_mut(cur_x) {
                        *tab = false;
                    }
                } else if first == 3 {
                    self.tabs.fill(false);
                }
            }
            b'J' => self.erase_display(first),
            b'K' => {
                if first <= 2 {
                    let (from, to) = match first {
                        0 => (cur_x, cols),
                        1 => (0, cur_x.saturating_add(1).min(cols)),
                        _ => (0, cols),
                    };
                    self.erase_live_row(cur_y, from, to, style);
                }
            }
            b'X' => {
                let to = cur_x.saturating_add(n).min(cols);
                self.erase_live_row(cur_y, cur_x, to, style);
            }
            b'@' => {
                let count = n.min(cols.saturating_sub(cur_x));
                if count > 0 {
                    self.screen_mut().grid.insert(cur_y, cur_x, count, style);
                    self.clear_selection_on_change();
                }
            }
            b'P' => {
                let count = n.min(cols.saturating_sub(cur_x));
                if count > 0 {
                    self.screen_mut().grid.delete(cur_y, cur_x, count, style);
                    self.clear_selection_on_change();
                }
            }
            b'L' | b'M' | b'S' | b'T' => {
                let line_op = final_byte == b'L' || final_byte == b'M';
                let (region_top, region_bottom) = {
                    let screen = self.screen();
                    (screen.top, screen.bottom.min(rows))
                };
                if line_op && (cur_y < region_top || cur_y >= region_bottom) {
                    return;
                }
                let start = if line_op { cur_y } else { region_top };
                let amount = n.min(region_bottom.saturating_sub(start));
                if amount > 0 {
                    let delta = if final_byte == b'L' || final_byte == b'T' {
                        -(amount as i64)
                    } else {
                        amount as i64
                    };
                    self.scroll_region(start, region_bottom, delta);
                }
                if line_op {
                    self.screen_mut().cursor.x = 0;
                }
            }
            b'r' => {
                let last = if values[1] == 0 {
                    rows
                } else {
                    values[1].min(rows)
                };
                if n >= last {
                    return;
                }
                let origin = self.origin;
                let screen = self.screen_mut();
                screen.top = n - 1;
                screen.bottom = last;
                screen.cursor.x = 0;
                screen.cursor.y = if origin { screen.top } else { 0 };
            }
            b'b' => {
                self.rep(n);
                return;
            }
            b's' => {
                self.save_cursor();
                return;
            }
            b'u' => {
                self.restore_cursor();
                return;
            }
            b't' => {
                self.window_op(first);
                return;
            }
            _ => return,
        }
        if final_byte == b'E' || final_byte == b'F' {
            self.screen_mut().cursor.x = 0;
        }
        self.screen_mut().cursor.wrap = false;
    }

    fn erase_display(&mut self, mode: usize) {
        if mode == 3 {
            let size = self.size;
            let screen = self.screen_mut();
            screen.grid.clear_history();
            if !screen.graphics.is_empty() {
                let rows = screen.grid.rows;
                screen.graphics.scroll(0, rows, 0, true, 0, size);
            }
            self.clear_selection();
            return;
        }
        if mode > 2 {
            return;
        }
        if mode == 2 {
            let size = self.size;
            let screen = self.screen_mut();
            let (grid, graphics) = (&screen.grid, &mut screen.graphics);
            if !graphics.is_empty() {
                graphics.clear_visible(size, Some(grid));
            }
        }
        let (cols, rows, cur_x, cur_y, bg) = {
            let screen = self.screen();
            (
                screen.grid.cols,
                screen.grid.rows,
                screen.cursor.x,
                screen.cursor.y,
                screen.cursor.style.bg,
            )
        };
        let style = Style {
            bg,
            ..Style::default()
        };
        match mode {
            0 => {
                self.erase_live_row(cur_y, cur_x, cols, style);
                for y in cur_y.saturating_add(1)..rows {
                    self.erase_live_row(y, 0, cols, style);
                }
            }
            1 => {
                self.erase_live_row(cur_y, 0, cur_x.saturating_add(1), style);
                for y in 0..cur_y {
                    self.erase_live_row(y, 0, cols, style);
                }
            }
            _ => {
                for y in 0..rows {
                    self.erase_live_row(y, 0, cols, style);
                }
            }
        }
        self.clear_selection_on_change();
    }

    fn erase_live_row(&mut self, y: usize, from: usize, to: usize, style: Style) {
        self.screen_mut().grid.erase(y, from, to, style);
        self.clear_selection_on_change();
    }

    fn rep(&mut self, n: usize) {
        let Some(ch) = self.last_printed else {
            return;
        };
        let cols = self.screen().grid.cols;
        let rows = self.screen().grid.rows;
        let mut left = n.min(cols.saturating_mul(rows));
        while left > 0 {
            self.print_char(ch);
            left -= 1;
        }
    }

    fn window_op(&mut self, first: usize) {
        let rows = self.screen().grid.rows;
        let cols = self.screen().grid.cols;
        let cell_height = usize::from(self.size.cell_height);
        let cell_width = usize::from(self.size.cell_width);
        match first {
            11 => self.reply("\x1b[1t"),
            13 => self.reply("\x1b[3;0;0t"),
            14 | 15 => {
                let text = format!(
                    "\x1b[{};{};{}t",
                    first - 10,
                    rows * cell_height,
                    cols * cell_width
                );
                self.reply(&text);
            }
            16 => {
                let text = format!("\x1b[6;{};{}t", cell_height, cell_width);
                self.reply(&text);
            }
            18 | 19 => {
                let text = format!("\x1b[{};{};{}t", first - 10, rows, cols);
                self.reply(&text);
            }
            _ => {}
        }
    }

    fn report_size_reply(&mut self) {
        let rows = self.screen().grid.rows;
        let cols = self.screen().grid.cols;
        let cell_height = usize::from(self.size.cell_height);
        let cell_width = usize::from(self.size.cell_width);
        let text = format!(
            "\x1b[48;{};{};{};{}t",
            rows,
            cols,
            rows * cell_height,
            cols * cell_width
        );
        self.reply(&text);
    }

    fn set_flag(&mut self, flag: TermMode, enabled: bool) {
        if enabled {
            self.mode.insert(flag);
        } else {
            self.mode.remove(flag);
        }
    }

    fn set_cursor_shape(&mut self, shape: CursorShape) {
        self.cursor_shape = shape;
        if self.using_alt() {
            self.alt_shape = shape;
        } else {
            self.normal_shape = shape;
        }
    }

    fn set_cursor_blink(&mut self, blink: bool) {
        self.cursor_blink = blink;
        if self.using_alt() {
            self.alt_blink = blink;
        } else {
            self.normal_blink = blink;
        }
    }

    fn set_mouse_mode(&mut self, flag: TermMode, enabled: bool) {
        self.mode.remove(TermMode::MOUSE_MODE);
        if enabled {
            self.mode.insert(flag);
        } else if !matches!(self.copy_selection, Some(CopySelection::Local(_))) {
            self.copy_selection = None;
        }
    }

    fn set_alt_screen(&mut self, mode: usize, enabled: bool) {
        if self.using_alt() == enabled {
            return;
        }
        self.normal.grid.scroll_view(i32::MIN);
        self.alternate.grid.scroll_view(i32::MIN);
        self.set_flag(TermMode::ALT_SCREEN, enabled);
        self.clear_selection();
        if mode != 47 {
            let visible = self.normal.cursor_visible;
            self.alternate.reset(visible);
            self.alt_shape = self.normal_shape;
            self.alt_blink = self.normal_blink;
        }
        self.cursor_shape = if enabled {
            self.alt_shape
        } else {
            self.normal_shape
        };
        self.cursor_blink = if enabled {
            self.alt_blink
        } else {
            self.normal_blink
        };
    }

    fn set_mode(
        &mut self,
        private: bool,
        mode: usize,
        enabled: bool,
        handler: &mut ClipboardHandler<'_>,
    ) {
        if !private {
            match mode {
                4 => self.insert = enabled,
                20 => self.set_flag(TermMode::LINE_FEED_NEW_LINE, enabled),
                _ => {}
            }
            return;
        }
        match mode {
            1 => self.set_flag(TermMode::APP_CURSOR, enabled),
            5 => self.reverse = enabled,
            6 => {
                self.origin = enabled;
                let screen = self.screen_mut();
                screen.cursor.x = 0;
                screen.cursor.y = if enabled { screen.top } else { 0 };
                screen.cursor.wrap = false;
            }
            7 => {
                self.wrap = enabled;
                if !enabled {
                    self.screen_mut().cursor.wrap = false;
                }
            }
            12 => self.set_cursor_blink(enabled),
            25 => self.screen_mut().cursor_visible = enabled,
            45 => self.reverse_wrap = enabled,
            47 | 1047 | 1049 => self.set_alt_screen(mode, enabled),
            66 => self.set_flag(TermMode::APP_KEYPAD, enabled),
            1000 => self.set_mouse_mode(TermMode::MOUSE_REPORT_CLICK, enabled),
            1002 => self.set_mouse_mode(TermMode::MOUSE_DRAG, enabled),
            1003 => self.set_mouse_mode(TermMode::MOUSE_MOTION, enabled),
            1004 => self.set_flag(TermMode::FOCUS_IN_OUT, enabled),
            1005 => self.set_flag(TermMode::UTF8_MOUSE, enabled),
            1006 => self.set_flag(TermMode::SGR_MOUSE, enabled),
            1007 => self.set_flag(TermMode::ALTERNATE_SCROLL, enabled),
            1048 if enabled => self.save_cursor(),
            1048 => self.restore_cursor(),
            2004 => self.set_flag(TermMode::BRACKETED_PASTE, enabled),
            2026 => {
                if enabled {
                    self.sync_deadline
                        .get_or_insert_with(|| Instant::now() + SYNC_TIMEOUT);
                } else {
                    self.sync_deadline = None;
                }
            }
            2031 => self.report_color_scheme = enabled,
            2048 => {
                self.report_size = enabled;
                if enabled {
                    self.report_size_reply();
                }
            }
            5522 => {
                self.paste_events = enabled;
                if !enabled {
                    handler(ClipboardEvent::Paste(None, false), &mut self.replies);
                }
            }
            _ => {}
        }
    }

    fn get_mode(&self, private: bool, mode: usize) -> Option<bool> {
        if !private {
            return match mode {
                4 => Some(self.insert),
                20 => Some(self.mode.contains(TermMode::LINE_FEED_NEW_LINE)),
                _ => None,
            };
        }
        match mode {
            1 => Some(self.mode.contains(TermMode::APP_CURSOR)),
            5 => Some(self.reverse),
            6 => Some(self.origin),
            7 => Some(self.wrap),
            12 => Some(self.cursor_blink),
            25 => Some(self.screen().cursor_visible),
            45 => Some(self.reverse_wrap),
            47 | 1047 | 1049 => Some(self.using_alt()),
            66 => Some(self.mode.contains(TermMode::APP_KEYPAD)),
            1000 => Some(self.mode.contains(TermMode::MOUSE_REPORT_CLICK)),
            1002 => Some(self.mode.contains(TermMode::MOUSE_DRAG)),
            1003 => Some(self.mode.contains(TermMode::MOUSE_MOTION)),
            1004 => Some(self.mode.contains(TermMode::FOCUS_IN_OUT)),
            1005 => Some(self.mode.contains(TermMode::UTF8_MOUSE)),
            1006 => Some(self.mode.contains(TermMode::SGR_MOUSE)),
            1007 => Some(self.mode.contains(TermMode::ALTERNATE_SCROLL)),
            2004 => Some(self.mode.contains(TermMode::BRACKETED_PASTE)),
            2026 => Some(self.sync_deadline.is_some()),
            2031 => Some(self.report_color_scheme),
            2048 => Some(self.report_size),
            5522 => Some(self.paste_events),
            _ => None,
        }
    }

    fn osc(&mut self, data: &[u8], focused: bool, handler: &mut ClipboardHandler<'_>) {
        if let Some(payload) = data.strip_prefix(b"52;") {
            if let Some((text, primary)) = crate::paste::osc52_copy(payload, focused) {
                // The application knows the logical text (e.g. without line numbers).
                // Both PRIMARY and CLIPBOARD can carry that logical selection.
                if let Some(CopySelection::Reported(snapshot)) = &mut self.copy_selection {
                    snapshot.clone_from(&text);
                }
                handler(ClipboardEvent::Copy { text, primary }, &mut self.replies);
            }
            return;
        }
        if let Some(payload) = osc_5522_payload(data) {
            handler(
                ClipboardEvent::Paste(Some(payload), self.paste_events),
                &mut self.replies,
            );
            return;
        }
        let indexed = matches!(osc_op(data), Some(4) | Some(104));
        let before = indexed.then_some(self.colors);
        attributes::osc(
            data,
            &mut self.colors,
            &mut self.color_overrides,
            &mut self.title,
            &mut self.replies,
            &self.defaults,
        );
        if before.is_some_and(|before| before != self.colors) {
            self.normal.graphics.recolor(&self.colors);
            self.alternate.graphics.recolor(&self.colors);
        }
    }

    fn graphics_apc(&mut self, apc: &[u8]) {
        let (cursor_x, cursor_y, cols) = {
            let screen = self.screen();
            (screen.cursor.x, screen.cursor.y, screen.grid.cols)
        };
        let size = self.size;
        let movement = {
            let using_alt = self.using_alt();
            let colors = &self.colors;
            let replies = &mut self.replies;
            let screen = if using_alt {
                &mut self.alternate
            } else {
                &mut self.normal
            };
            let (grid, graphics) = (&screen.grid, &mut screen.graphics);
            graphics.execute(apc, (cursor_x, cursor_y), size, colors, replies, Some(grid))
        };
        if let Some((cols_moved, rows_moved)) = movement {
            let right = cursor_x.saturating_add(cols_moved);
            let wrap = right >= cols;
            self.advance(rows_moved.saturating_sub(1) + usize::from(wrap));
            self.screen_mut().cursor.x = if wrap { 0 } else { right };
        }
    }

    fn request_status(&mut self, request: &[u8]) {
        if request == b" q" {
            let mode = caret_mode(self.cursor_shape, self.cursor_blink);
            let text = format!("\x1bP1$r{mode} q\x1b\\");
            self.reply(&text);
        } else if request == b"r" {
            let screen = self.screen();
            let text = format!("\x1bP1$r{};{}r\x1b\\", screen.top + 1, screen.bottom);
            self.reply(&text);
        } else {
            self.reply("\x1bP0$r\x1b\\");
        }
    }
}

fn cell_width(ch: char) -> u8 {
    let cp = ch as u32;
    if cp < 0x80 || ch == PLACEHOLDER || cp == 0xad {
        return 1;
    }
    if wide_two(cp) {
        return 2;
    }
    match ch.width() {
        Some(width) => width.min(2) as u8,
        None => 0,
    }
}

fn caret_mode(shape: CursorShape, blink: bool) -> u8 {
    let steady = match shape {
        CursorShape::Block | CursorShape::Hollow => 2,
        CursorShape::Underline => 4,
        CursorShape::Beam => 6,
    };
    steady - u8::from(blink)
}

fn osc_5522_payload(data: &[u8]) -> Option<&[u8]> {
    if data == b"5522" {
        return Some(&[]);
    }
    data.strip_prefix(b"5522;")
}

fn osc_op(data: &[u8]) -> Option<u16> {
    let end = data
        .iter()
        .position(|&byte| byte == b';')
        .unwrap_or(data.len());
    let bytes = &data[..end];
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
    u16::try_from(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Color, StyleFlags};

    fn window(cols: u16, rows: u16) -> WindowSize {
        WindowSize {
            num_cols: cols,
            num_lines: rows,
            cell_width: 8,
            cell_height: 16,
        }
    }

    fn terminal(cols: u16, rows: u16) -> Terminal {
        Terminal::new(window(cols, rows))
    }

    fn terminal_with_history(cols: u16, rows: u16, history: usize) -> Terminal {
        let mut term = terminal(cols, rows);
        term.normal.grid =
            crate::grid::Grid::new(usize::from(cols).max(1), usize::from(rows).max(1), history);
        term
    }

    /// Visible row text without trailing default blank cells.
    fn line(term: &Terminal, y: usize) -> String {
        let row = term.row(y);
        let mut end = row.cells.len();
        while end > 0 {
            let cell = &row.cells[end - 1];
            if cell.width == 1
                && cell.ch == ' '
                && cell.extra.is_empty()
                && cell.style == Style::default()
            {
                end -= 1;
            } else {
                break;
            }
        }
        let mut out = String::new();
        for cell in &row.cells[..end] {
            if cell.width == 0 {
                continue;
            }
            out.push(cell.ch);
            out.push_str(&cell.extra);
        }
        out
    }

    fn replies(term: &mut Terminal) -> String {
        String::from_utf8(term.take_replies()).expect("replies are UTF-8")
    }

    #[test]
    fn split_pty_chunks_wrap_wide_and_reply() {
        let mut term = terminal(4, 3);
        for byte in "ab中\u{301}D\r\nE".as_bytes() {
            term.feed(std::slice::from_ref(byte));
        }
        assert_eq!(line(&term, 0), "ab中\u{301}");
        assert!(term.row(0).wrapped);
        assert_eq!(term.row(0).cells[2].width, 2);
        assert_eq!(term.row(0).cells[3].width, 0);
        assert_eq!(term.row(0).cells[2].extra, "\u{301}");
        assert_eq!(line(&term, 1), "D");
        assert_eq!(line(&term, 2), "E");
        assert_eq!(term.cursor(), Some((1, 2)));

        term.feed(b"\x1b[6");
        assert!(term.take_replies().is_empty());
        term.feed(b"n");
        assert_eq!(replies(&mut term), "\x1b[3;2R");
        assert!(term.take_replies().is_empty());

        for byte in b"\x1b[c\x1b[>c\x1b[=c\x1b[5n" {
            term.feed(std::slice::from_ref(byte));
        }
        assert_eq!(replies(&mut term), "\x1b[?62;22c\x1b[>1;100;0c\x1b[0n");
    }

    #[test]
    fn chunk_boundaries_do_not_change_terminal_state() {
        let stream = b"\x1b[?2004h\x1b[1;31mhello \xe4\xb8\xad\xcc\x81\x1b[0m\r\n\x1b[2;3H\x1b[?25lworld\x1b]0;title\x1b\\\x1b[6n\x1b[?25h";
        let mut whole = terminal(12, 3);
        whole.feed(stream);
        let mut split1 = terminal(12, 3);
        for byte in stream {
            split1.feed(std::slice::from_ref(byte));
        }
        let mut split3 = terminal(12, 3);
        for chunk in stream.chunks(3) {
            split3.feed(chunk);
        }
        let whole_replies = whole.take_replies();
        for other in [&mut split1, &mut split3] {
            for y in 0..3 {
                assert_eq!(whole.row(y), other.row(y));
            }
            assert_eq!(whole.cursor(), other.cursor());
            assert_eq!(whole.mode, other.mode);
            assert_eq!(whole.title, other.title);
            assert_eq!(whole.colors, other.colors);
            assert_eq!(whole_replies, other.take_replies());
        }
        assert_eq!(line(&whole, 0), "hello 中\u{301}");
        assert_eq!(line(&whole, 1), "  world");
        assert_eq!(whole.title.as_deref(), Some("title"));
        assert_eq!(whole.cursor(), Some((7, 1)));
        assert_eq!(whole.row(0).cells[0].style.fg, Color::Indexed(1));
        assert!(whole.row(0).cells[0].style.flags.contains(StyleFlags::BOLD));
    }

    #[test]
    fn autowrap_wide_edges_and_wrap_mode() {
        let mut term = terminal(3, 3);
        term.feed(b"abcd");
        assert_eq!(line(&term, 0), "abc");
        assert!(term.row(0).wrapped);
        assert_eq!(line(&term, 1), "d");
        assert_eq!(term.cursor(), Some((1, 1)));

        term.feed(b"\x1b[?7l\x1b[Habcdef");
        assert_eq!(line(&term, 0), "abf");
        assert_eq!(term.cursor(), Some((2, 0)));

        term.feed("\x1b[?7h\x1b[Hx中".as_bytes());
        assert_eq!(line(&term, 0), "x中");
        assert_eq!(term.cursor(), Some((2, 0)));
        term.feed("\x1b[1;3H界".as_bytes());
        assert!(term.row(0).wrapped);
        assert_eq!(line(&term, 1), "界");
        assert_eq!(term.cursor(), Some((2, 1)));

        let mut narrow = terminal(1, 2);
        narrow.feed("中a".as_bytes());
        assert_eq!(line(&narrow, 0), "中");
        assert_eq!(line(&narrow, 1), "a");
        assert_eq!(narrow.cursor(), Some((0, 1)));
    }

    #[test]
    fn cursor_editing_erase_and_tabs() {
        let mut term = terminal(6, 3);
        term.feed(b"abcdef\r\n123456\r\nghijkl\x1b[H");
        assert_eq!(term.cursor(), Some((0, 0)));
        term.feed(b"\x1b[2C\x1b[2@");
        assert_eq!(line(&term, 0), "ab  cd");
        term.feed(b"\x1b[2P");
        assert_eq!(line(&term, 0), "abcd");
        term.feed(b"\x1b[2X");
        assert_eq!(line(&term, 0), "ab");
        term.feed(b"\x1b[2G\x1b[0K");
        assert_eq!(line(&term, 0), "a");
        term.feed(b"\x1b[2K");
        assert_eq!(line(&term, 0), "");
        term.feed(b"\x1b[2J");
        assert_eq!(line(&term, 1), "");
        assert_eq!(line(&term, 2), "");
        term.feed(b"\x1b[41m\x1b[2K");
        assert_eq!(term.row(0).cells[0].style.bg, Color::Indexed(1));
        assert_eq!(term.row(0).cells[5].style.bg, Color::Indexed(1));

        let mut moves = terminal(10, 5);
        moves.feed(b"\x1b[3;4H");
        assert_eq!(moves.cursor(), Some((3, 2)));
        moves.feed(b"\x1b[2A");
        assert_eq!(moves.cursor(), Some((3, 0)));
        moves.feed(b"\x1b[5B");
        assert_eq!(moves.cursor(), Some((3, 4)));
        moves.feed(b"\x1b[2D");
        assert_eq!(moves.cursor(), Some((1, 4)));
        moves.feed(b"\x1b[9C");
        assert_eq!(moves.cursor(), Some((9, 4)));
        moves.feed(b"\x1b[1;1H\x1b[3G\x1b[4d");
        assert_eq!(moves.cursor(), Some((2, 3)));
        moves.feed(b"\x1b[F");
        assert_eq!(moves.cursor(), Some((0, 2)));
        moves.feed(b"\x1b[E");
        assert_eq!(moves.cursor(), Some((0, 3)));

        let mut tabs = terminal(20, 2);
        tabs.feed(b"\t\t\t");
        assert_eq!(tabs.cursor(), Some((19, 0)));
        tabs.feed(b"\x1b[5G\x1bH\r\t");
        assert_eq!(tabs.cursor(), Some((4, 0)));
        tabs.feed(b"\x1b[3g\r\t");
        assert_eq!(tabs.cursor(), Some((19, 0)));
    }

    #[test]
    fn scroll_region_origin_and_line_operations() {
        let mut term = terminal(5, 5);
        term.feed(b"0\r\n1\r\n2\r\n3\r\n4");
        term.feed(b"\x1b[2;4r\x1b[2;1HX\n\n\n");
        for (y, expected) in ["0", "2", "3", "", "4"].iter().enumerate() {
            assert_eq!(line(&term, y), *expected, "row {y}");
        }
        assert_eq!(term.cursor(), Some((1, 3)));

        term.feed(b"\x1b[2;1H\x1bM");
        for (y, expected) in ["0", "", "2", "3", "4"].iter().enumerate() {
            assert_eq!(line(&term, y), *expected, "row {y}");
        }
        term.feed(b"\x1b[2S");
        for (y, expected) in ["0", "3", "", "", "4"].iter().enumerate() {
            assert_eq!(line(&term, y), *expected, "row {y}");
        }
        term.feed(b"\x1b[1T");
        for (y, expected) in ["0", "", "3", "", "4"].iter().enumerate() {
            assert_eq!(line(&term, y), *expected, "row {y}");
        }
        term.feed(b"\x1b[3;1H\x1b[L");
        assert_eq!(line(&term, 2), "");
        assert_eq!(line(&term, 3), "3");
        term.feed(b"\x1b[M");
        assert_eq!(line(&term, 2), "3");
        assert_eq!(line(&term, 3), "");

        // Line operations outside the scrolling region are ignored.
        term.feed(b"\x1b[1;1H\x1b[4G\x1b[L");
        assert_eq!(term.cursor(), Some((3, 0)));
        assert_eq!(line(&term, 2), "3");

        term.feed(b"\x1b[r");
        term.feed(b"\x1b[2;4r\x1b[?6h");
        assert_eq!(term.cursor(), Some((0, 1)));
        term.feed(b"\x1b[1;1H\x1b[6n");
        assert_eq!(replies(&mut term), "\x1b[1;1R");
        term.feed(b"\x1b[?6l");
        assert_eq!(term.cursor(), Some((0, 0)));
    }

    #[test]
    fn alt_screen_cursor_shape_and_soft_reset() {
        let mut term = terminal(10, 3);
        term.feed(b"\x1b[4 qshell");
        assert_eq!(term.cursor_shape, CursorShape::Underline);
        assert!(!term.cursor_blink);
        assert_eq!(term.cursor(), Some((5, 0)));

        term.feed(b"\x1b[?1049h");
        assert!(term.mode.contains(TermMode::ALT_SCREEN));
        assert_eq!(term.cursor_shape, CursorShape::Underline);
        assert!(!term.cursor_blink);
        assert_eq!(term.cursor(), Some((0, 0)));
        assert_eq!(line(&term, 0), "");
        term.feed(b"nvim\x1b[2 q\x1b[?25l");
        assert_eq!(term.cursor_shape, CursorShape::Block);
        assert!(!term.cursor_blink);
        assert_eq!(term.cursor(), None);
        assert_eq!(line(&term, 0), "nvim");

        term.feed(b"\x1b[?1049l");
        assert!(!term.mode.contains(TermMode::ALT_SCREEN));
        assert_eq!(term.cursor_shape, CursorShape::Underline);
        assert!(!term.cursor_blink);
        assert_eq!(term.cursor(), Some((5, 0)));
        assert_eq!(line(&term, 0), "shell");

        term.feed(b"\x1b[?1049h");
        assert_eq!(line(&term, 0), "");
        assert_eq!(term.cursor_shape, CursorShape::Underline);
        assert!(!term.cursor_blink);
        assert_eq!(term.cursor(), Some((0, 0)));
        term.feed(b"\x1b[?1049l");

        term.feed(b"\x1b[?1048h\x1b[1;1H\x1b[?1048l");
        assert_eq!(term.cursor(), Some((5, 0)));

        term.feed(b"\x1b[?47h");
        assert_eq!(line(&term, 0), "");
        term.feed(b"alt");
        assert_eq!(term.cursor(), Some((3, 0)));
        term.feed(b"\x1b[?47l");
        assert_eq!(line(&term, 0), "shell");
        assert_eq!(term.cursor(), Some((5, 0)));
        term.feed(b"\x1b[?47h");
        assert_eq!(line(&term, 0), "alt");
        assert_eq!(term.cursor(), Some((3, 0)));
        term.feed(b"\x1b[?47l");

        term.feed(b"\x1b[4 q\x1b[?1049h\x1b[?2004h\x1b[?1h\x1b[2 q\x1b[!p");
        assert!(term.mode.contains(TermMode::ALT_SCREEN));
        assert!(!term.mode.contains(TermMode::BRACKETED_PASTE));
        assert!(!term.mode.contains(TermMode::APP_CURSOR));
        assert!(term.mode.contains(TermMode::ALTERNATE_SCROLL));
        assert_eq!(term.cursor_shape, CursorShape::Beam);
        assert!(term.cursor_blink);
        term.feed(b"soft");
        assert_eq!(line(&term, 0), "soft");
        term.feed(b"\x1b[?1049l");
        assert!(!term.mode.contains(TermMode::ALT_SCREEN));
        assert_eq!(term.cursor_shape, CursorShape::Underline);
        assert!(!term.cursor_blink);
        assert_eq!(line(&term, 0), "shell");

        term.feed(b"\x1b[?1049h\x1b[?2004h\x1bc");
        assert_eq!(term.mode, TermMode::default());
        assert_eq!(term.cursor_shape, CursorShape::Beam);
        assert!(term.cursor_blink);
        assert_eq!(term.title, None);
        assert_eq!(line(&term, 0), "");
        assert_eq!(term.cursor(), Some((0, 0)));
    }

    #[test]
    fn synchronized_output_parses_split_progress_updates_and_replies_immediately() {
        let mut term = terminal(20, 3);
        term.feed(b"compiling\r\nold\x1b[?2026$p\x1b[?20");
        assert_eq!(replies(&mut term), "\x1b[?2026;2$y");
        assert_eq!(term.sync_deadline(), None);

        term.feed(b"26h\r\x1b[1A\x1b[J");
        let deadline = term.sync_deadline().unwrap();
        term.feed(b"building\x1b[?2026$p\x1b[6n\x1b[?2026");
        assert_eq!(replies(&mut term), "\x1b[?2026;1$y\x1b[1;9R");
        assert_eq!(term.sync_deadline(), Some(deadline));

        term.feed(b"l\x1b[?2026$p");
        assert_eq!(term.sync_deadline(), None);
        assert_eq!(replies(&mut term), "\x1b[?2026;2$y");
        assert_eq!(line(&term, 0), "building");
        assert_eq!(line(&term, 1), "");
    }

    #[test]
    fn synchronized_output_releases_on_timeout_or_reset() {
        let mut term = terminal(10, 3);
        term.feed(b"\x1b[?2026h");
        let deadline = term.sync_deadline().unwrap();
        term.feed(b"\x1b[?2026hpartial");
        assert!(!term.expire_sync(deadline - Duration::from_millis(1)));
        assert!(term.expire_sync(deadline));
        assert!(!term.expire_sync(deadline));
        term.feed(b"\x1b[?2026$p");
        assert_eq!(replies(&mut term), "\x1b[?2026;2$y");
        assert_eq!(line(&term, 0), "partial");

        for reset in [b"\x1b[!p".as_slice(), b"\x1bc"] {
            term.feed(b"\x1b[?2026h");
            term.feed(reset);
            assert_eq!(term.sync_deadline(), None);
        }
    }

    #[test]
    fn modes_decrqm_and_removed_capabilities() {
        let mut term = terminal(10, 3);
        assert_eq!(term.mode, TermMode::ALTERNATE_SCROLL);

        term.feed(b"\x1b[?2004$p");
        assert_eq!(replies(&mut term), "\x1b[?2004;2$y");
        term.feed(b"\x1b[?2004h\x1b[?2004$p");
        assert_eq!(replies(&mut term), "\x1b[?2004;1$y");
        assert!(term.mode.contains(TermMode::BRACKETED_PASTE));
        term.feed(b"\x1b[?2004l\x1b[?2004$p");
        assert_eq!(replies(&mut term), "\x1b[?2004;2$y");

        for removed in [1015u32, 1016] {
            let query = format!("\x1b[?{removed}$p");
            term.feed(query.as_bytes());
            assert_eq!(replies(&mut term), format!("\x1b[?{removed};0$y"));
        }

        term.feed(b"\x1b[?5522$p");
        assert_eq!(replies(&mut term), "\x1b[?5522;2$y");
        term.feed(b"\x1b[?2004;5522h\x1b[?5522$p");
        assert_eq!(replies(&mut term), "\x1b[?5522;1$y");
        assert!(term.mode.contains(TermMode::BRACKETED_PASTE));
        assert!(term.paste_events);
        term.feed(b"\x1b[?5522l\x1b[?5522$p\x1b[?2004l");
        assert_eq!(replies(&mut term), "\x1b[?5522;2$y");
        assert!(!term.paste_events);
        term.feed(b"\x1b[?12$p");
        assert_eq!(replies(&mut term), "\x1b[?12;1$y");
        term.feed(b"\x1b[?12l\x1b[?12$p\x1b[?12h");
        assert_eq!(replies(&mut term), "\x1b[?12;2$y");
        assert!(term.cursor_blink);

        term.feed(b"\x1b[?1000h");
        assert_eq!(
            term.mode & TermMode::MOUSE_MODE,
            TermMode::MOUSE_REPORT_CLICK
        );
        term.feed(b"\x1b[?1002h\x1b[?1000$p\x1b[?1002$p");
        assert_eq!(term.mode & TermMode::MOUSE_MODE, TermMode::MOUSE_DRAG);
        assert_eq!(replies(&mut term), "\x1b[?1000;2$y\x1b[?1002;1$y");
        term.feed(b"\x1b[?1003h\x1b[?1003l");
        assert!(!term.mode.intersects(TermMode::MOUSE_MODE));

        term.feed(b"\x1b[?1005h\x1b[?1006h\x1b[?1005$p\x1b[?1006$p");
        assert!(term.mode.contains(TermMode::UTF8_MOUSE));
        assert!(term.mode.contains(TermMode::SGR_MOUSE));
        assert_eq!(replies(&mut term), "\x1b[?1005;1$y\x1b[?1006;1$y");
        term.feed(b"\x1b[?1005l\x1b[?1006l");

        term.feed(b"\x1b[?1004h\x1b[?1h\x1b[?25l\x1b[?25$p");
        assert!(term.mode.contains(TermMode::FOCUS_IN_OUT));
        assert!(term.mode.contains(TermMode::APP_CURSOR));
        assert_eq!(term.cursor(), None);
        assert_eq!(replies(&mut term), "\x1b[?25;2$y");
        term.feed(b"\x1b[?25h");
        assert_eq!(term.cursor(), Some((0, 0)));

        term.feed(b"\x1b=\x1b[?66$p");
        assert!(term.mode.contains(TermMode::APP_KEYPAD));
        assert_eq!(replies(&mut term), "\x1b[?66;1$y");
        term.feed(b"\x1b>");
        assert!(!term.mode.contains(TermMode::APP_KEYPAD));

        term.feed(b"\x1b[?5h\x1b[?5$p\x1b[?5l");
        assert_eq!(replies(&mut term), "\x1b[?5;1$y");
        assert!(!term.reverse);

        term.feed(b"\x1b[?45h\x1b[abc\r\nx\r\x08");
        assert_eq!(term.cursor(), Some((9, 0)));
        term.feed(b"\x1b[?45l");

        term.feed(b"\x1b[4h\x1b[4$p\x1b[4l\x1b[4$p");
        assert_eq!(replies(&mut term), "\x1b[4;1$y\x1b[4;2$y");
        term.feed(b"\x1b[?999$p\x1b[999$p");
        assert_eq!(replies(&mut term), "\x1b[?999;0$y\x1b[999;0$y");

        let mut lnm = terminal(5, 2);
        lnm.feed(b"\x1b[20h\x1b[20$p");
        assert!(lnm.mode.contains(TermMode::LINE_FEED_NEW_LINE));
        assert_eq!(replies(&mut lnm), "\x1b[20;1$y");
        lnm.feed(b"a\nb");
        assert_eq!(line(&lnm, 0), "a");
        assert_eq!(line(&lnm, 1), "b");
    }

    #[test]
    fn colors_title_sgr_and_osc_replies() {
        let mut term = terminal(8, 2);
        assert_eq!(term.title, None);
        assert_eq!(term.colors, [None; 259]);

        term.feed(b"\x1b]0;hello\x07");
        assert_eq!(term.title.as_deref(), Some("hello"));
        term.feed(b"\x1b]2;world\x1b\\");
        assert_eq!(term.title.as_deref(), Some("world"));
        term.feed(b"\x1b]0;\x1b\\");
        assert_eq!(term.title.as_deref(), Some(""));

        term.feed(b"\x1b[1;31mX\x1b[0mY\x1b[38;2;1;2;3mZ");
        assert_eq!(term.row(0).cells[0].style.fg, Color::Indexed(1));
        assert!(term.row(0).cells[0].style.flags.contains(StyleFlags::BOLD));
        assert_eq!(term.row(0).cells[1].style, Style::default());
        assert_eq!(term.row(0).cells[2].style.fg, Color::Rgb(1, 2, 3));
        term.feed(b"\x1b[5;58;5;42mB\x1b[0m");
        assert!(term.row(0).cells[3].style.flags.contains(StyleFlags::BLINK));
        assert_eq!(
            term.row(0).cells[3].style.underline_color,
            Color::Indexed(42)
        );

        term.feed(b"\x1b]10;#123456\x1b\\\x1b]11;#abcdef\x1b\\");
        assert_eq!(term.colors[256], Some(0x123456));
        assert_eq!(term.colors[257], Some(0xabcdef));
        term.feed(b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\");
        assert_eq!(
            replies(&mut term),
            "\x1b]10;rgb:1212/3434/5656\x1b\\\x1b]11;rgb:abab/cdcd/efef\x1b\\"
        );
        term.feed(b"\x1b]4;1;#ff0000\x1b\\\x1b]4;1;?\x1b\\");
        assert_eq!(term.colors[1], Some(0xff0000));
        assert_eq!(replies(&mut term), "\x1b]4;1;rgb:ffff/0000/0000\x1b\\");
        term.feed(b"\x1b]104;1\x1b\\");
        assert_eq!(term.colors[1], None);

        term.feed(b"\x1bc");
        assert_eq!(term.title, None);
        assert_eq!(term.colors, [None; 259]);
    }

    #[test]
    fn selection_omits_only_implicit_wide_wrap_padding() {
        for text in ["abc界d", "abc 界d", "ab  界d", "ab 界d"] {
            let mut term = terminal(4, 3);
            term.feed(text.as_bytes());
            term.start_selection(0, 0);
            term.update_selection(3, 1);
            assert_eq!(term.selection_text().as_deref(), Some(text));
            term.feed(b"\r\nX\r\nY");
            term.scroll(1);
            term.start_selection(3, 1);
            term.update_selection(0, 0);
            assert_eq!(term.selection_text().as_deref(), Some(text));
        }
    }

    #[test]
    fn selection_text_wraps_wide_and_clears() {
        let mut term = terminal(4, 3);
        term.feed("ab中\u{301}D\r\nE".as_bytes());
        term.start_selection(1, 2);
        term.update_selection(3, 0);
        assert_eq!(term.selection_bounds(), Some((3, 0, 1, 2)));
        assert!(term.selected(3, 0));
        assert!(!term.selected(2, 0));
        assert!(term.selected(0, 1));
        assert!(term.selected(1, 2));
        assert!(!term.selected(2, 2));
        assert_eq!(term.selection_text().as_deref(), Some("中\u{301}D\nE"));

        term.start_selection(3, 0);
        term.update_selection(1, 2);
        assert_eq!(term.selection_bounds(), Some((3, 0, 1, 2)));
        assert_eq!(term.selection_text().as_deref(), Some("中\u{301}D\nE"));
        term.clear_selection();
        assert_eq!(term.selection_bounds(), None);
        assert_eq!(term.selection_text(), None);
        assert!(!term.selected(0, 0));

        let mut wide = terminal(5, 2);
        wide.feed("a中b".as_bytes());
        wide.start_selection(2, 0);
        wide.update_selection(2, 0);
        assert_eq!(wide.selection_bounds(), Some((2, 0, 2, 0)));
        assert_eq!(wide.selection_text().as_deref(), Some("中"));
        wide.start_selection(1, 0);
        wide.update_selection(1, 0);
        assert_eq!(wide.selection_text().as_deref(), Some("中"));
        wide.start_selection(3, 0);
        wide.update_selection(3, 0);
        assert_eq!(wide.selection_text().as_deref(), Some("b"));

        let mut trim = terminal(8, 2);
        trim.feed(b"  hi  \r\ncd");
        trim.start_selection(0, 0);
        trim.update_selection(5, 0);
        assert_eq!(trim.selection_text().as_deref(), Some("  hi"));
        trim.start_selection(4, 0);
        trim.update_selection(5, 0);
        assert_eq!(trim.selection_text().as_deref(), Some(""));
        trim.start_selection(0, 0);
        trim.update_selection(1, 1);
        assert_eq!(trim.selection_text().as_deref(), Some("  hi\ncd"));

        let mut wrapped = terminal(4, 3);
        wrapped.feed(b"abcdef");
        wrapped.start_selection(0, 0);
        wrapped.update_selection(1, 1);
        assert_eq!(wrapped.selection_text().as_deref(), Some("abcdef"));

        let mut clearing = terminal(5, 2);
        clearing.feed(b"hello");
        clearing.start_selection(0, 0);
        clearing.update_selection(2, 0);
        clearing.feed(b"\x1b[2;2H");
        assert!(clearing.selection_text().is_some());
        clearing.feed(b"\x1b[6n");
        assert!(clearing.selection_text().is_some());
        clearing.feed(b"x");
        assert_eq!(clearing.selection_text(), None);

        clearing.start_selection(0, 0);
        clearing.update_selection(2, 0);
        clearing.resize(window(6, 2));
        assert_eq!(clearing.selection_text(), None);

        clearing.start_selection(0, 0);
        clearing.update_selection(2, 0);
        clearing.feed(b"\x1b[?1049h");
        assert_eq!(clearing.selection_text(), None);

        clearing.feed(b"\x1b[?1049l");
        clearing.start_selection(99, 99);
        clearing.update_selection(0, 0);
        assert_eq!(clearing.cursor(), Some((2, 1)));
        assert!(clearing.selection_text().is_some());
    }

    #[test]
    fn selection_scrolls_absolute_rows_and_clips() {
        let mut term = terminal(5, 2);
        term.feed(b"0\r\n1\r\n2\r\n3");
        term.start_selection(0, 1);
        assert!(term.can_scroll_selection(1));
        assert!(!term.can_scroll_selection(-1));
        assert!(!term.can_scroll_selection(0));
        assert!(term.scroll_selection(1, 0, 0));
        assert_eq!(term.selection_bounds(), Some((0, 0, 4, 1)));
        assert!(term.selected(4, 0));
        assert!(term.selected(0, 1));
        assert_eq!(term.selection_text().as_deref(), Some("1\n2\n3"));
        assert!(term.scroll_selection(1, 0, 0));
        assert_eq!(term.selection_text().as_deref(), Some("0\n1\n2\n3"));
        assert!(!term.can_scroll_selection(1));
        assert!(!term.scroll_selection(1, 0, 0));
        assert_eq!(term.selection_text().as_deref(), Some("0\n1\n2\n3"));
        assert!(term.can_scroll_selection(-1));
        assert!(term.scroll_selection(-1, 0, 1));
        assert_eq!(term.selection_bounds(), Some((0, 1, 4, 1)));
        assert_eq!(term.selection_text().as_deref(), Some("2\n3"));
        assert!(term.scroll_selection(-1, 0, 0));
        assert_eq!(term.selection_bounds(), Some((0, 0, 0, 1)));
        assert!(!term.can_scroll_selection(-1));
        assert!(!term.scroll_selection(-1, 0, 0));

        let mut up = terminal(5, 2);
        up.feed(b"0\r\n1\r\n2\r\n3");
        up.scroll(2);
        up.start_selection(0, 0);
        assert!(up.scroll_selection(-1, 4, 1));
        assert_eq!(up.selection_bounds(), Some((0, 0, 4, 1)));
        assert_eq!(up.selection_text().as_deref(), Some("0\n1\n2"));
        assert!(up.scroll_selection(-1, 4, 1));
        assert_eq!(up.selection_bounds(), Some((0, 0, 4, 1)));
        assert_eq!(up.selection_text().as_deref(), Some("0\n1\n2\n3"));
        assert!(!up.can_scroll_selection(-1));
    }

    #[test]
    fn selection_absolute_edges_reverse_wide_and_clear() {
        let mut rev = terminal(4, 2);
        rev.feed(b"abcd\r\nefgh");
        rev.start_selection(2, 0);
        rev.update_selection(1, 1);
        assert_eq!(rev.selection_bounds(), Some((2, 0, 1, 1)));
        assert_eq!(rev.selection_text().as_deref(), Some("cd\nef"));
        rev.update_selection(0, 0);
        assert_eq!(rev.selection_bounds(), Some((0, 0, 2, 0)));
        assert!(rev.selected(0, 0));
        assert!(!rev.selected(3, 0));
        assert_eq!(rev.selection_text().as_deref(), Some("abc"));

        let mut wrap = terminal(4, 2);
        wrap.feed("ab中\u{301}D\r\nE\r\nF".as_bytes());
        wrap.scroll(2);
        wrap.start_selection(0, 0);
        assert!(wrap.scroll_selection(-1, 1, 1));
        assert_eq!(wrap.selection_bounds(), Some((0, 0, 1, 1)));
        assert_eq!(wrap.selection_text().as_deref(), Some("ab中\u{301}D\nE"));

        let mut limits = terminal(5, 2);
        limits.feed(b"0\r\n1\r\n2\r\n3");
        assert!(!limits.can_scroll_selection(1));
        limits.start_selection(0, 0);
        assert!(limits.can_scroll_selection(1));
        assert!(limits.scroll_selection(i32::MAX, 4, 1));
        assert!(!limits.can_scroll_selection(1));
        assert!(!limits.scroll_selection(1, 0, 0));
        assert!(limits.can_scroll_selection(-1));
        assert!(limits.scroll_selection(i32::MIN, 0, 0));
        assert!(!limits.can_scroll_selection(-1));
        assert!(limits.scroll_selection(1, 0, 0));
        assert!(limits.selection_text().is_some());
        limits.scroll(1);
        assert_eq!(limits.selection_text(), None);
        assert!(!limits.can_scroll_selection(-1));

        let mut alt = terminal(5, 2);
        alt.feed(b"\x1b[?1049h");
        alt.start_selection(0, 0);
        assert!(!alt.can_scroll_selection(1));
        assert!(!alt.scroll_selection(1, 0, 0));
    }

    #[test]
    fn selection_eviction_translates_clamps_and_clears() {
        let mut selection = Selection {
            anchor: Point { x: 2, y: 5 },
            end: Point { x: 1, y: 3 },
            word: Some(WordSelection {
                initial: (Point { x: 0, y: 1 }, Point { x: 2, y: 2 }),
                target: (Point { x: 1, y: 3 }, Point { x: 3, y: 4 }),
            }),
        };
        assert!(selection.evict_rows(2));
        assert_eq!(
            selection,
            Selection {
                anchor: Point { x: 2, y: 3 },
                end: Point { x: 1, y: 1 },
                word: Some(WordSelection {
                    initial: (Point { x: 0, y: 0 }, Point { x: 2, y: 0 }),
                    target: (Point { x: 1, y: 1 }, Point { x: 3, y: 2 }),
                }),
            }
        );
        let mut clamped = Selection {
            anchor: Point { x: 1, y: 2 },
            end: Point { x: 3, y: 4 },
            word: None,
        };
        assert!(clamped.evict_rows(3));
        assert_eq!(
            clamped,
            Selection {
                anchor: Point { x: 0, y: 0 },
                end: Point { x: 3, y: 1 },
                word: None,
            }
        );
        let mut crossed = Selection {
            anchor: Point { x: 3, y: 2 },
            end: Point { x: 1, y: 3 },
            word: None,
        };
        assert!(crossed.evict_rows(3));
        assert_eq!(
            crossed,
            Selection {
                anchor: Point { x: 0, y: 0 },
                end: Point { x: 1, y: 0 },
                word: None,
            }
        );
        let mut reversed = Selection {
            anchor: Point { x: 1, y: 3 },
            end: Point { x: 3, y: 2 },
            word: Some(WordSelection {
                initial: (Point { x: 0, y: 2 }, Point { x: 0, y: 2 }),
                target: (Point { x: 2, y: 3 }, Point { x: 3, y: 3 }),
            }),
        };
        assert!(reversed.evict_rows(3));
        assert_eq!(
            reversed,
            Selection {
                anchor: Point { x: 1, y: 0 },
                end: Point { x: 0, y: 0 },
                word: Some(WordSelection {
                    initial: (Point { x: 0, y: 0 }, Point { x: 0, y: 0 }),
                    target: (Point { x: 2, y: 0 }, Point { x: 3, y: 0 }),
                }),
            }
        );
        let mut gone = Selection {
            anchor: Point { x: 0, y: 1 },
            end: Point { x: 4, y: 2 },
            word: Some(WordSelection {
                initial: (Point { x: 0, y: 1 }, Point { x: 4, y: 2 }),
                target: (Point { x: 0, y: 1 }, Point { x: 4, y: 2 }),
            }),
        };
        assert!(!gone.evict_rows(3));
    }

    #[test]
    fn dragging_selection_survives_refresh_erase_and_redraw() {
        let mut term = terminal(8, 3);
        term.feed(b"abcdef\r\nghijkl\r\nmnopqr");
        term.start_selection(1, 0);
        term.update_selection(3, 1);
        assert_eq!(term.selection_bounds(), Some((1, 0, 3, 1)));
        assert_eq!(term.selection_text().as_deref(), Some("bcdef\nghij"));
        term.set_selection_dragging(true);

        term.feed(b"\x1b[1;2HXY");
        assert_eq!(term.selection_bounds(), Some((1, 0, 3, 1)));
        assert_eq!(term.selection_text().as_deref(), Some("XYdef\nghij"));
        term.feed(b"\x1b[1;1H\x1b[K");
        assert_eq!(term.selection_bounds(), Some((1, 0, 3, 1)));
        term.feed(b"\x1b[1;1H\x1b[2@");
        assert_eq!(term.selection_bounds(), Some((1, 0, 3, 1)));
        term.feed(b"\x1b[1;1H\x1b[2P");
        assert_eq!(term.selection_bounds(), Some((1, 0, 3, 1)));
        term.feed(b"\x1b[1;1H\x1b[2X");
        assert_eq!(term.selection_bounds(), Some((1, 0, 3, 1)));
        term.feed(b"\x1b#8");
        assert_eq!(term.selection_bounds(), Some((1, 0, 3, 1)));

        term.feed(b"\x1b[2J\x1b[Hfinal\r\nsecond\r\nthird");
        assert_eq!(term.selection_bounds(), Some((1, 0, 3, 1)));
        assert!(term.selected(1, 0));
        assert!(term.selected(3, 1));
        assert_eq!(term.selection_text().as_deref(), Some("inal\nseco"));

        term.set_selection_dragging(false);
        assert_eq!(term.selection_text().as_deref(), Some("inal\nseco"));
        term.feed(b"\x1b[1;1Hx");
        assert_eq!(term.selection_bounds(), None);
        assert_eq!(term.selection_text(), None);
    }

    #[test]
    fn dragging_selection_history_growth_keeps_view() {
        let mut term = terminal(4, 3);
        term.feed(b"000\r\n111\r\n222");
        term.start_selection(0, 1);
        term.update_selection(3, 2);
        assert_eq!(term.selection_bounds(), Some((0, 1, 3, 2)));
        assert_eq!(term.selection_text().as_deref(), Some("111\n222"));
        term.set_selection_dragging(true);

        term.feed(b"\r\n333");
        assert_eq!(term.view(), 1);
        assert_eq!(term.selection_bounds(), Some((0, 1, 3, 2)));
        assert_eq!(term.selection_text().as_deref(), Some("111\n222"));
        assert_eq!(line(&term, 0), "000");
        assert_eq!(line(&term, 1), "111");
        assert_eq!(line(&term, 2), "222");

        term.feed(b"\r\n444");
        assert_eq!(term.view(), 2);
        assert_eq!(term.selection_bounds(), Some((0, 1, 3, 2)));
        assert_eq!(term.selection_text().as_deref(), Some("111\n222"));
        assert_eq!(line(&term, 0), "000");
        assert_eq!(line(&term, 1), "111");
        assert_eq!(line(&term, 2), "222");

        term.set_selection_dragging(false);
        assert_eq!(term.selection_text().as_deref(), Some("111\n222"));
        term.feed(b"\r\n555");
        assert_eq!(term.selection_bounds(), None);
        assert_eq!(term.selection_text(), None);
    }

    #[test]
    fn dragging_selection_history_eviction_translates_and_clears() {
        let mut term = terminal_with_history(4, 2, 2);
        term.feed(b"000\r\n111\r\n222\r\n333");
        assert_eq!(term.screen().grid.history_len(), 2);
        assert_eq!(line(&term, 0), "222");
        assert_eq!(line(&term, 1), "333");
        term.start_selection(0, 0);
        term.update_selection(3, 1);
        assert_eq!(term.selection_bounds(), Some((0, 0, 3, 1)));
        assert_eq!(term.selection_text().as_deref(), Some("222\n333"));
        term.set_selection_dragging(true);

        term.feed(b"\r\n444");
        assert_eq!(term.view(), 1);
        assert_eq!(term.selection_bounds(), Some((0, 0, 3, 1)));
        assert_eq!(term.selection_text().as_deref(), Some("222\n333"));
        assert_eq!(line(&term, 0), "222");
        assert_eq!(line(&term, 1), "333");

        term.feed(b"\r\n555");
        assert_eq!(term.view(), 2);
        assert_eq!(term.selection_bounds(), Some((0, 0, 3, 1)));
        assert_eq!(term.selection_text().as_deref(), Some("222\n333"));
        assert_eq!(line(&term, 0), "222");
        assert_eq!(line(&term, 1), "333");

        term.feed(b"\r\n666");
        assert_eq!(term.view(), 2);
        assert_eq!(term.selection_bounds(), Some((0, 0, 3, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("333"));
        assert_eq!(line(&term, 0), "333");
        assert_eq!(line(&term, 1), "444");

        term.feed(b"\r\n777");
        assert_eq!(term.selection_bounds(), None);
        assert_eq!(term.selection_text(), None);
        assert!(!term.selection_dragging);
    }

    #[test]
    fn dragging_selection_local_and_alt_scroll_preserve_screen_coords() {
        let mut term = terminal(5, 3);
        term.feed(b"a\r\nb\r\nc");
        term.feed(b"\x1b[2;3r\x1b[2;1H");
        term.start_selection(0, 1);
        term.update_selection(0, 2);
        assert_eq!(term.selection_bounds(), Some((0, 1, 0, 2)));
        assert_eq!(term.selection_text().as_deref(), Some("b\nc"));
        term.set_selection_dragging(true);
        term.feed(b"\r\n\r\nx");
        assert_eq!(term.view(), 0);
        assert_eq!(term.selection_bounds(), Some((0, 1, 0, 2)));
        assert_eq!(term.selection_text().as_deref(), Some("c\nx"));
        assert_eq!(line(&term, 0), "a");
        assert_eq!(line(&term, 1), "c");
        assert_eq!(line(&term, 2), "x");

        let mut alt = terminal(5, 2);
        alt.feed(b"\x1b[?1049h0\r\n1\r\n2\r\n3");
        assert_eq!(line(&alt, 0), "2");
        assert_eq!(line(&alt, 1), "3");
        alt.start_selection(0, 0);
        alt.update_selection(0, 1);
        assert_eq!(alt.selection_bounds(), Some((0, 0, 0, 1)));
        assert_eq!(alt.selection_text().as_deref(), Some("2\n3"));
        alt.set_selection_dragging(true);
        alt.feed(b"\r\n4");
        assert_eq!(alt.view(), 0);
        assert_eq!(alt.selection_bounds(), Some((0, 0, 0, 1)));
        assert_eq!(alt.selection_text().as_deref(), Some("3\n4"));
        alt.feed(b"\x1b[?1049l");
        assert_eq!(alt.selection_bounds(), None);
        alt.feed(b"\x1b[?1049h");
        assert_eq!(alt.selection_bounds(), None);
    }

    #[test]
    fn released_selection_survives_output_scroll_but_not_screen_switch() {
        let mut term = terminal(5, 2);
        term.feed(b"\x1b[?1049hhello\r\nworld");
        term.start_selection(0, 0);
        term.update_selection(4, 0);
        term.remember_selection(&term.selection_text().unwrap());
        term.feed(b"\r\n");
        assert_eq!(term.selection_bounds(), None);
        assert_eq!(term.copy_selection_text().as_deref(), Some("hello"));
        term.feed(b"\x1b[?1049l");
        assert_eq!(term.copy_selection_text(), None);
    }

    #[test]
    fn dragging_selection_explicit_clears() {
        let mut term = terminal(5, 2);
        term.feed(b"hello\r\nworld");
        let select = |term: &mut Terminal| {
            term.start_selection(0, 0);
            term.update_selection(2, 0);
            term.set_selection_dragging(true);
        };

        select(&mut term);
        term.feed(b"\x1b[3J");
        assert_eq!(term.selection_bounds(), None);
        assert!(!term.selection_dragging);

        select(&mut term);
        term.feed(b"\x1bc");
        assert_eq!(term.selection_bounds(), None);
        assert!(!term.selection_dragging);

        select(&mut term);
        term.resize(window(6, 2));
        assert_eq!(term.selection_bounds(), None);
        assert!(!term.selection_dragging);

        select(&mut term);
        term.feed(b"\x1b[?1049h");
        assert_eq!(term.selection_bounds(), None);
        assert!(!term.selection_dragging);
        term.feed(b"\x1b[?1049l");
        assert_eq!(term.selection_bounds(), None);

        select(&mut term);
        term.clear_selection();
        assert_eq!(term.selection_bounds(), None);
        assert!(!term.selection_dragging);
    }

    #[test]
    fn dragging_wide_selection_survives_history_growth() {
        let mut term = terminal(4, 3);
        term.feed("ab中\u{301}D\r\nE".as_bytes());
        term.start_selection(1, 2);
        term.update_selection(3, 0);
        assert_eq!(term.selection_bounds(), Some((3, 0, 1, 2)));
        assert_eq!(term.selection_text().as_deref(), Some("中\u{301}D\nE"));
        term.set_selection_dragging(true);
        term.feed(b"\r\nF");
        assert_eq!(term.view(), 1);
        assert_eq!(term.selection_bounds(), Some((3, 0, 1, 2)));
        assert_eq!(term.selection_text().as_deref(), Some("中\u{301}D\nE"));
        assert!(term.selected(3, 0));
        assert!(term.selected(1, 2));
        term.set_selection_dragging(false);
        term.feed(b"\r\nG");
        assert_eq!(term.selection_bounds(), None);
    }

    #[test]
    fn dragging_selection_preserves_existing_view() {
        let mut term = terminal(4, 3);
        term.feed(b"000\r\n111\r\n222\r\n333");
        term.scroll(1);
        assert_eq!(term.view(), 1);
        term.start_selection(0, 0);
        term.update_selection(3, 0);
        assert_eq!(term.selection_text().as_deref(), Some("000"));
        term.set_selection_dragging(true);
        term.feed(b"\r\n444");
        assert_eq!(term.view(), 2);
        assert_eq!(term.selection_bounds(), Some((0, 0, 3, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("000"));
    }

    #[test]
    fn dragging_selection_survives_viewport_scroll() {
        let mut term = terminal(4, 3);
        term.feed(b"000\r\n111\r\n222\r\n333");
        term.start_selection(0, 0);
        term.update_selection(3, 0);
        assert_eq!(term.selection_text().as_deref(), Some("111"));
        term.set_selection_dragging(true);
        term.scroll(1);
        assert_eq!(term.view(), 1);
        assert_eq!(term.selection_text().as_deref(), Some("111"));
        term.set_selection_dragging(false);
        term.scroll(-1);
        assert_eq!(term.view(), 0);
        assert_eq!(term.selection_bounds(), None);
    }

    #[test]
    fn word_selection_extends_reverses_and_breaks() {
        let mut term = terminal(40, 2);
        term.feed(b"foo bar-baz:key https://x/y?z=1 !");
        term.start_word_selection(1, 0);
        assert_eq!(term.selection_bounds(), Some((0, 0, 2, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("foo"));
        term.update_selection(24, 0);
        assert_eq!(term.selection_bounds(), Some((0, 0, 30, 0)));
        assert_eq!(
            term.selection_text().as_deref(),
            Some("foo bar-baz:key https://x/y?z=1")
        );
        term.update_selection(1, 0);
        assert_eq!(term.selection_bounds(), Some((0, 0, 2, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("foo"));
        term.start_word_selection(5, 0);
        assert_eq!(term.selection_bounds(), Some((4, 0, 10, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("bar-baz"));
        term.update_selection(13, 0);
        assert_eq!(term.selection_bounds(), Some((4, 0, 14, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("bar-baz:key"));
        term.update_selection(5, 0);
        assert_eq!(term.selection_bounds(), Some((4, 0, 10, 0)));
        term.start_word_selection(13, 0);
        assert_eq!(term.selection_bounds(), Some((12, 0, 14, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("key"));
        term.start_word_selection(11, 0);
        assert_eq!(term.selection_bounds(), Some((11, 0, 11, 0)));
        assert_eq!(term.selection_text().as_deref(), Some(":"));
        term.update_selection(13, 0);
        assert_eq!(term.selection_bounds(), Some((11, 0, 14, 0)));
        term.start_word_selection(17, 0);
        assert_eq!(term.selection_bounds(), Some((16, 0, 30, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("https://x/y?z=1"));
        term.start_word_selection(3, 0);
        assert_eq!(term.selection_bounds(), None);
        assert_eq!(term.selection_text(), None);
        term.start_word_selection(32, 0);
        assert_eq!(term.selection_bounds(), Some((32, 0, 32, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("!"));
        term.start_selection(1, 0);
        term.update_selection(4, 0);
        assert_eq!(term.selection_bounds(), Some((1, 0, 4, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("oo b"));

        let mut url = terminal(5, 2);
        url.feed(b"abcd://ef");
        url.start_word_selection(4, 0);
        assert_eq!(url.selection_bounds(), Some((0, 0, 3, 1)));
        assert_eq!(url.selection_text().as_deref(), Some("abcd://ef"));
    }

    #[test]
    fn word_selection_wraps_history_and_scrolls() {
        let mut wrap = terminal(4, 2);
        wrap.feed(b"abcdefghij");
        wrap.start_word_selection(0, 1);
        assert_eq!(wrap.selection_bounds(), Some((0, 0, 1, 1)));
        assert_eq!(wrap.selection_text().as_deref(), Some("abcdefghij"));
        wrap.update_selection(1, 1);
        assert_eq!(wrap.selection_text().as_deref(), Some("abcdefghij"));

        let mut hard = terminal(4, 2);
        hard.feed(b"abcd\r\nefgh\r\nij");
        hard.start_word_selection(0, 1);
        assert_eq!(hard.selection_bounds(), Some((0, 1, 1, 1)));
        assert_eq!(hard.selection_text().as_deref(), Some("ij"));

        let mut scroll = terminal(5, 2);
        scroll.feed(b"aa bb\r\ncc dd\r\nee ff");
        scroll.start_word_selection(4, 1);
        assert_eq!(scroll.selection_bounds(), Some((3, 1, 4, 1)));
        assert_eq!(scroll.selection_text().as_deref(), Some("ff"));
        assert!(scroll.scroll_selection(1, 0, 0));
        assert_eq!(scroll.selection_bounds(), Some((0, 0, 4, 1)));
        assert_eq!(
            scroll.selection_text().as_deref(),
            Some("aa bb\ncc dd\nee ff")
        );
        assert!(scroll.scroll_selection(-1, 4, 1));
        assert_eq!(scroll.selection_bounds(), Some((3, 1, 4, 1)));
        assert_eq!(scroll.selection_text().as_deref(), Some("ff"));
    }

    #[test]
    fn word_selection_wide_emoji_placeholder_and_blank() {
        let mut wide = terminal(18, 2);
        wide.feed("中文\u{301}测试 😀! next".as_bytes());
        wide.start_word_selection(2, 0);
        assert_eq!(wide.selection_bounds(), Some((0, 0, 7, 0)));
        assert_eq!(wide.selection_text().as_deref(), Some("中文\u{301}测试"));
        assert!(wide.selected(7, 0));
        wide.start_word_selection(10, 0);
        assert_eq!(wide.selection_bounds(), Some((9, 0, 10, 0)));
        assert_eq!(wide.selection_text().as_deref(), Some("😀"));
        wide.start_word_selection(11, 0);
        assert_eq!(wide.selection_bounds(), Some((11, 0, 11, 0)));
        assert_eq!(wide.selection_text().as_deref(), Some("!"));
        wide.start_word_selection(8, 0);
        assert_eq!(wide.selection_bounds(), None);
        wide.start_word_selection(13, 0);
        assert_eq!(wide.selection_text().as_deref(), Some("next"));

        let mut placeholder = terminal(4, 2);
        placeholder.feed("\u{10eeee}\u{305}".as_bytes());
        placeholder.start_word_selection(0, 0);
        assert_eq!(placeholder.selection_bounds(), Some((0, 0, 0, 0)));
        assert_eq!(
            placeholder.selection_text().as_deref(),
            Some("\u{10eeee}\u{305}")
        );
        let mut blank = terminal(4, 2);
        blank.start_word_selection(99, 99);
        assert_eq!(blank.selection_bounds(), None);
    }

    #[test]
    fn word_drag_survives_history_eviction_and_clears_when_gone() {
        let mut term = terminal_with_history(5, 2, 2);
        term.feed(b"aa bb\r\ncc dd\r\nee ff\r\ngg hh");
        term.start_word_selection(0, 0);
        term.set_selection_dragging(true);
        term.update_selection(0, 1);
        assert_eq!(term.selection_bounds(), Some((0, 0, 1, 1)));
        assert_eq!(term.selection_text().as_deref(), Some("ee ff\ngg"));

        term.feed(b"\r\n");
        assert_eq!(term.view(), 1);
        assert_eq!(term.selection_bounds(), Some((0, 0, 1, 1)));
        assert_eq!(term.selection_text().as_deref(), Some("ee ff\ngg"));

        term.feed(b"\r\n");
        assert_eq!(term.view(), 2);
        assert_eq!(term.selection_bounds(), Some((0, 0, 1, 1)));
        assert_eq!(term.selection_text().as_deref(), Some("ee ff\ngg"));

        term.feed(b"\r\n");
        assert_eq!(term.selection_bounds(), Some((0, 0, 1, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("gg"));

        term.feed(b"\r\n");
        assert_eq!(term.selection_bounds(), None);
        assert_eq!(term.selection_text(), None);
        assert!(!term.selection_dragging);
    }

    #[test]
    fn word_drag_redraw_invalidates_target_and_hard_switches_clear() {
        let mut term = terminal(20, 2);
        term.feed(b"alpha beta gamma");
        term.start_word_selection(6, 0);
        term.set_selection_dragging(true);
        term.update_selection(11, 0);
        assert_eq!(term.selection_bounds(), Some((6, 0, 15, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("beta gamma"));
        term.feed(b"\x1b[1;12Hxy   ");
        assert_eq!(term.selection_bounds(), Some((6, 0, 15, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("beta xy"));
        assert_eq!(
            term.selection.unwrap().word.unwrap().target,
            (Point { x: 6, y: 0 }, Point { x: 9, y: 0 })
        );
        term.update_selection(11, 0);
        assert_eq!(term.selection_bounds(), Some((6, 0, 12, 0)));
        assert_eq!(term.selection_text().as_deref(), Some("beta xy"));

        let mut local = terminal(8, 3);
        local.feed(b"aa bb\r\ncc dd\r\nee ff");
        local.feed(b"\x1b[2;3r");
        local.start_word_selection(0, 1);
        local.set_selection_dragging(true);
        local.update_selection(0, 2);
        assert_eq!(local.selection_bounds(), Some((0, 1, 1, 2)));
        assert_eq!(local.selection_text().as_deref(), Some("cc dd\nee"));
        local.feed(b"\x1b[3;1H\r\n");
        assert_eq!(local.selection_bounds(), Some((0, 1, 1, 2)));
        local.update_selection(0, 2);
        assert_eq!(local.selection_bounds(), Some((0, 1, 0, 2)));

        term.feed(b"\x1b[?1049h");
        assert_eq!(term.selection_bounds(), None);
        assert_eq!(term.selection_text(), None);
        assert!(!term.selection_dragging);
        term.feed(b"\x1b[?1049l");
        term.feed(b"\x1b[1;1Halpha beta gamma");
        term.start_word_selection(6, 0);
        term.set_selection_dragging(true);
        term.update_selection(11, 0);
        assert_eq!(term.selection_bounds(), Some((6, 0, 15, 0)));
        term.feed(b"\x1bc");
        assert_eq!(term.selection_bounds(), None);
        assert_eq!(term.selection_text(), None);
        assert!(!term.selection_dragging);
    }

    #[test]
    fn hard_line_breaks_clear_stale_wrap() {
        let mut term = terminal(20, 2);
        term.feed(b"aaaaaaaaaaaaaaaaaaaaa");
        assert!(term.row(0).wrapped);
        term.feed(b"\x1b[1;1H12345678901234567890\r\nq\x1b[1;1H");
        assert!(!term.row(0).wrapped);
        assert_eq!(line(&term, 0), "12345678901234567890");
        assert_eq!(line(&term, 1), "q");
        term.start_selection(0, 0);
        term.update_selection(0, 1);
        assert_eq!(
            term.selection_text().as_deref(),
            Some("12345678901234567890\nq")
        );
        term.resize(window(24, 2));
        assert_eq!(line(&term, 0), "12345678901234567890");
        assert_eq!(line(&term, 1), "q");
        term.feed(b"\x1b[2;1H\r\nz");
        term.scroll(1);
        term.start_selection(0, 0);
        term.update_selection(0, 1);
        assert_eq!(
            term.selection_text().as_deref(),
            Some("12345678901234567890\nq")
        );

        let mut split = terminal(20, 2);
        split.feed(b"aaaaaaaaaaaaaaaaaaaaa");
        split.feed(b"\x1b[1;1H12345678901234567890\r");
        split.feed(b"\nq\x1b[1;1H");
        assert!(!split.row(0).wrapped);
        split.start_selection(0, 0);
        split.update_selection(0, 1);
        assert_eq!(
            split.selection_text().as_deref(),
            Some("12345678901234567890\nq")
        );

        let mut wide = terminal(10, 2);
        wide.feed("aaaaaaaaaaa".as_bytes());
        assert!(wide.row(0).wrapped);
        wide.feed("\x1b[1;1H中文中文中\r\nq".as_bytes());
        assert!(!wide.row(0).wrapped);
        wide.start_selection(0, 0);
        wide.update_selection(0, 1);
        assert_eq!(wide.selection_text().as_deref(), Some("中文中文中\nq"));

        let cases: [&[u8]; 5] = [b"\n", b"\x0b", b"\x0c", b"\x1bE", b"\x1bD"];
        for seq in cases {
            let mut control = terminal(5, 2);
            control.feed(b"aaaaaa");
            assert!(control.row(0).wrapped);
            control.feed(b"\x1b[1;1Habcde");
            control.feed(seq);
            assert!(!control.row(0).wrapped, "sequence {seq:?}");
        }

        let mut soft = terminal(20, 2);
        soft.feed(b"aaaaaaaaaaaaaaaaaaaaa");
        soft.feed(b"\r");
        assert!(soft.row(0).wrapped);
        soft.start_selection(0, 0);
        soft.update_selection(0, 1);
        let expected = "a".repeat(21);
        assert_eq!(soft.selection_text().as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn resize_pending_wrap_preserves_last_glyph() {
        for (input, cols, rows, expected) in [
            ("abcd", 4, 4, ["abcd", "e", ""]),
            ("abcd", 6, 3, ["abcde", "", ""]),
            ("abcd", 3, 3, ["abc", "de", ""]),
            ("abcd", 2, 3, ["ab", "cd", "e"]),
            ("ab界", 6, 3, ["ab界e", "", ""]),
            ("ab界", 3, 3, ["ab", "界e", ""]),
        ] {
            let mut term = terminal(4, 3);
            term.feed(input.as_bytes());
            term.resize(window(cols, rows));
            term.feed(b"e");
            for (y, text) in expected.into_iter().enumerate() {
                assert_eq!(line(&term, y), text, "{input} at {cols}x{rows}, row {y}");
            }
        }
    }

    #[test]
    fn resize_reflow_tabs_and_size_queries() {
        let mut term = terminal(5, 3);
        term.feed(b"abcdefgh");
        assert_eq!(line(&term, 0), "abcde");
        assert!(term.row(0).wrapped);
        assert_eq!(line(&term, 1), "fgh");
        term.resize(window(10, 3));
        assert_eq!(line(&term, 0), "abcdefgh");
        assert_eq!(line(&term, 1), "");
        assert_eq!(term.cursor(), Some((8, 0)));
        assert!(!term.row(0).wrapped);

        let mut report = terminal(5, 3);
        report.feed(b"\x1b[?2048h");
        assert_eq!(replies(&mut report), "\x1b[48;3;5;48;40t");
        report.resize(window(10, 4));
        assert_eq!(replies(&mut report), "\x1b[48;4;10;64;80t");
        report.feed(b"\x1b[14t\x1b[15t\x1b[16t\x1b[18t\x1b[19t\x1b[11t\x1b[13t");
        assert_eq!(
            replies(&mut report),
            "\x1b[4;64;80t\x1b[5;64;80t\x1b[6;16;8t\x1b[8;4;10t\x1b[9;4;10t\x1b[1t\x1b[3;0;0t"
        );

        let mut tabs = terminal(20, 2);
        tabs.resize(window(10, 2));
        tabs.feed(b"\r\t");
        assert_eq!(tabs.cursor(), Some((8, 0)));
        tabs.resize(window(20, 2));
        tabs.feed(b"\r\t\t");
        assert_eq!(tabs.cursor(), Some((16, 0)));
    }

    #[test]
    fn scrollback_view_cursor_and_erase_history() {
        let mut term = terminal(5, 2);
        term.feed(b"0\r\n1\r\n2\r\n3");
        assert_eq!(line(&term, 0), "2");
        assert_eq!(line(&term, 1), "3");
        term.scroll(1);
        assert_eq!(line(&term, 0), "1");
        assert_eq!(line(&term, 1), "2");
        assert_eq!(term.view(), 1);
        assert_eq!(term.cursor(), None);
        term.scroll(1);
        assert_eq!(line(&term, 0), "0");
        assert_eq!(line(&term, 1), "1");
        term.scroll(-1);
        assert_eq!(line(&term, 0), "1");
        term.scroll(-99);
        assert_eq!(line(&term, 0), "2");
        assert_eq!(term.view(), 0);
        assert_eq!(term.cursor(), Some((1, 1)));
        term.scroll(99);
        assert_eq!(line(&term, 0), "0");
        term.scroll(i32::MIN);
        assert_eq!(line(&term, 0), "2");
        assert_eq!(term.cursor(), Some((1, 1)));
        term.feed(b"\x1b[3J");
        term.scroll(1);
        assert_eq!(line(&term, 0), "2");

        let mut visible = terminal(5, 3);
        visible.feed(b"0\r\n1\r\n2\r\n3\x1b[1;1H");
        assert_eq!(visible.cursor(), Some((0, 0)));
        visible.scroll(1);
        assert_eq!(line(&visible, 0), "0");
        assert_eq!(line(&visible, 1), "1");
        assert_eq!(visible.cursor(), Some((0, 1)));
        assert_eq!(visible.row(1), visible.screen().grid.live(0));
    }

    #[test]
    fn dec_graphics_decaln_and_rep() {
        let mut term = terminal(6, 2);
        term.feed(b"\x1b(0lqk");
        assert_eq!(line(&term, 0), "┌─┐");
        term.feed(b"\x1b(Blqk");
        assert_eq!(line(&term, 0), "┌─┐lqk");

        let mut so = terminal(6, 2);
        so.feed(b"\x1b)0\x0ex\x0fx");
        assert_eq!(line(&so, 0), "│x");

        let mut ss2 = terminal(6, 2);
        ss2.feed(b"\x1b*0\x1bNqq");
        assert_eq!(line(&ss2, 0), "─q");

        let mut decaln = terminal(4, 2);
        decaln.feed(b"\x1b#8");
        assert_eq!(line(&decaln, 0), "EEEE");
        assert_eq!(line(&decaln, 1), "EEEE");
        assert!(!decaln.row(0).wrapped);

        let mut rep = terminal(6, 2);
        rep.feed(b"a\x1b[3b");
        assert_eq!(line(&rep, 0), "aaaa");
        assert_eq!(rep.cursor(), Some((4, 0)));
    }

    #[test]
    fn sgr_cursor_save_restore_insert_and_scroll_style() {
        let mut term = terminal(10, 2);
        term.feed(b"\x1b[1;31mA\x1b7\x1b[0mB\x1b8C");
        assert_eq!(term.row(0).cells[0].ch, 'A');
        assert_eq!(term.row(0).cells[0].style.fg, Color::Indexed(1));
        assert!(term.row(0).cells[0].style.flags.contains(StyleFlags::BOLD));
        assert_eq!(term.row(0).cells[1].ch, 'C');
        assert_eq!(term.row(0).cells[1].style.fg, Color::Indexed(1));
        assert!(term.row(0).cells[1].style.flags.contains(StyleFlags::BOLD));
        assert_eq!(term.cursor(), Some((2, 0)));

        term.feed(b"\x1b[s\x1b[2;5H\x1b[u");
        assert_eq!(term.cursor(), Some((2, 0)));

        let mut insert = terminal(5, 1);
        insert.feed(b"abc\x1b[1G\x1b[4hXY");
        assert_eq!(line(&insert, 0), "XYabc");
        insert.feed(b"\x1b[4l");
        insert.feed(b"\x1b[1;1HZ");
        assert_eq!(line(&insert, 0), "ZYabc");

        let mut shapes = terminal(4, 2);
        for (param, expected) in [
            (0, CursorShape::Beam),
            (1, CursorShape::Block),
            (2, CursorShape::Block),
            (3, CursorShape::Underline),
            (4, CursorShape::Underline),
            (5, CursorShape::Beam),
            (6, CursorShape::Beam),
            (7, CursorShape::Beam),
        ] {
            let seq = format!("\x1b[{param} q");
            shapes.feed(seq.as_bytes());
            assert_eq!(shapes.cursor_shape, expected, "param {param}");
        }

        let mut scroll = terminal(4, 2);
        scroll.feed(b"\x1b[42ma\n\n");
        assert_eq!(scroll.row(1).cells[0].style.bg, Color::Indexed(2));
    }

    #[test]
    fn combining_emoji_clusters_and_overwrite() {
        let mut term = terminal(8, 2);
        term.feed("e\u{301}\u{302}\u{303}\u{304}".as_bytes());
        let cell = &term.row(0).cells[0];
        assert_eq!(cell.ch, 'e');
        assert_eq!(cell.extra, "\u{301}\u{302}\u{303}");
        assert_eq!(term.cursor(), Some((1, 0)));
        term.feed("a\u{200d}\u{1f600}".as_bytes());
        let cell = &term.row(0).cells[1];
        assert_eq!(cell.ch, 'a');
        assert_eq!(cell.extra, "\u{200d}\u{1f600}");
        assert_eq!(term.cursor(), Some((2, 0)));
        term.feed(b"\x1b[1Gz");
        let cell = &term.row(0).cells[0];
        assert_eq!(cell.ch, 'z');
        assert!(cell.extra.is_empty());

        let mut flag = terminal(8, 2);
        flag.feed("🇺🇸".as_bytes());
        let cell = &flag.row(0).cells[0];
        assert_eq!(cell.ch, '🇺');
        assert_eq!(cell.extra, "🇸");
        assert_eq!(cell.width, 1);

        let mut skin = terminal(8, 2);
        skin.feed("👍🏽".as_bytes());
        let cell = &skin.row(0).cells[0];
        assert_eq!(cell.ch, '👍');
        assert_eq!(cell.extra, "🏽");
        assert_eq!(cell.width, 2);
        assert_eq!(skin.row(0).cells[1].width, 0);
        assert_eq!(skin.cursor(), Some((2, 0)));

        let mut overwrite = terminal(8, 2);
        overwrite.feed("中".as_bytes());
        overwrite.feed(b"\x1b[1;2Ha");
        assert_eq!(overwrite.row(0).cells[0].ch, ' ');
        assert_eq!(overwrite.row(0).cells[0].width, 1);
        assert_eq!(overwrite.row(0).cells[1].ch, 'a');

        let mut placeholder = terminal(4, 2);
        placeholder.feed("\u{10eeee}\u{305}".as_bytes());
        let cell = &placeholder.row(0).cells[0];
        assert_eq!(cell.ch, '\u{10eeee}');
        assert_eq!(cell.width, 1);
        assert_eq!(cell.extra, "\u{305}");
        assert_eq!(placeholder.cursor(), Some((1, 0)));
    }

    #[test]
    fn combining_append_keeps_row_content_and_selection_rules() {
        let mut term = terminal(12, 2);
        term.feed(b"ab\x1b[1;6HX\x1b[1;3H");
        let before = term.row_stamp(0).unwrap();
        term.start_selection(0, 0);
        term.feed("\u{301}".as_bytes());
        assert_eq!(term.row(0).cells[1].ch, 'b');
        assert_eq!(term.row(0).cells[1].extra, "\u{301}");
        assert_eq!(term.row(0).cells[5].ch, 'X');
        assert_eq!(term.selection_text(), None);
        assert_ne!(term.row_stamp(0).unwrap(), before);

        let mut full = terminal(8, 2);
        full.feed("e\u{301}\u{302}\u{303}".as_bytes());
        full.start_selection(0, 0);
        full.feed("\u{304}".as_bytes());
        assert_eq!(full.row(0).cells[0].extra, "\u{301}\u{302}\u{303}");
        assert!(full.selection_text().is_some());
        assert_eq!(line(&full, 0), "e\u{301}\u{302}\u{303}");
    }

    #[test]
    fn tui_alternate_screen_flow() {
        let mut term = terminal(10, 4);
        term.feed(
            b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H\x1b[1;44;37m  editor  \x1b[0m\r\n\x1b[4;1H\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[?1004h",
        );
        assert_eq!(
            term.mode,
            TermMode::ALT_SCREEN
                | TermMode::ALTERNATE_SCROLL
                | TermMode::BRACKETED_PASTE
                | TermMode::MOUSE_REPORT_CLICK
                | TermMode::SGR_MOUSE
                | TermMode::FOCUS_IN_OUT
        );
        assert_eq!(term.cursor(), None);
        assert_eq!(line(&term, 0), "  editor  ");
        assert_eq!(term.row(0).cells[0].style.bg, Color::Indexed(4));
        assert_eq!(term.row(0).cells[0].style.fg, Color::Indexed(7));
        assert!(term.row(0).cells[0].style.flags.contains(StyleFlags::BOLD));
        term.feed(b"\x1b[7m\x1b[4;1H\x1b[Kstatus");
        assert_eq!(line(&term, 3), "status");
        assert!(
            term.row(3).cells[0]
                .style
                .flags
                .contains(StyleFlags::INVERSE)
        );
        term.feed(b"\x1b[?25h\x1b[?1049l");
        assert!(!term.mode.contains(TermMode::ALT_SCREEN));
        assert_eq!(term.cursor(), Some((0, 0)));
        term.feed(b"shell");
        assert_eq!(line(&term, 0), "shell");
    }

    #[test]
    fn ascii_batching_matches_zoot() {
        let mut term = terminal(5, 4);
        term.feed(b"abcdefghijklmnopqrs\x1b[?7l12345678");
        assert!(term.row(0).wrapped);
        assert!(term.row(1).wrapped);
        assert!(term.row(2).wrapped);
        assert!(!term.row(3).wrapped);
        assert_eq!(term.row(3).cells[3].ch, 's');
        assert_eq!(term.row(3).cells[4].ch, '8');
        term.feed(b"\x1b[H\x1b[4hXY\x1b[4l\x1b(0qxl\x1b(B");
        assert_eq!(term.row(0).cells[0].ch, 'X');
        assert_eq!(term.row(0).cells[1].ch, 'Y');
        assert_eq!(term.row(0).cells[2].ch, '─');
        assert_eq!(term.row(0).cells[3].ch, '│');
        assert_eq!(term.row(0).cells[4].ch, '┌');
    }

    #[test]
    fn unicode_batches_preserve_rep_and_wide_edges() {
        let mut term = terminal(5, 3);
        term.feed("\x1b[32m甲乙丙丁\x1b[b\x1b[6n".as_bytes());
        assert!(term.row(0).wrapped);
        assert!(term.row(1).wrapped);
        assert_eq!(term.row(0).cells[2].ch, '乙');
        assert_eq!(term.row(0).cells[4].ch, ' ');
        assert_eq!(term.row(1).cells[0].ch, '丙');
        assert_eq!(term.row(1).cells[1].width, 0);
        assert_eq!(term.row(2).cells[0].ch, '丁');
        assert_eq!(term.row(2).cells[1].style.fg, Color::Indexed(2));
        assert_eq!(replies(&mut term), "\x1b[3;3R");
        term.feed("\x1b[?7l\x1b[H甲乙丙".as_bytes());
        assert_eq!(term.row(0).cells[2].ch, ' ');
        assert_eq!(term.row(0).cells[3].ch, '丙');
        assert_eq!(term.row(0).cells[4].width, 0);
    }

    #[test]
    fn forwards_copy_shortcut_only_after_tui_opt_in() {
        let mut term = terminal(10, 3);
        assert!(!term.forwards_copy_shortcut());
        // Real xh enable sequence: 1003 leaves MOUSE_MOTION active.
        term.feed(
            b"\x1b[?1049h\x1b[?7l\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1015h\x1b[?1006h\x1b[?2004h\x1b[?5522h\x1b[>3u",
        );
        assert!(term.forwards_copy_shortcut());
        term.feed(b"\x1b[?1003l\x1b[?1002h");
        assert!(term.forwards_copy_shortcut());
        term.feed(b"\x1b[?5522l");
        assert!(!term.forwards_copy_shortcut());
        term.feed(b"\x1b[?5522h\x1b[?1049l");
        assert!(!term.forwards_copy_shortcut(), "not on the alt screen");
        term.feed(b"\x1b[?1049h\x1b[?1006l");
        assert!(!term.forwards_copy_shortcut(), "1006 is missing");
        term.feed(b"\x1b[?1006h\x1b[>4u");
        assert!(!term.forwards_copy_shortcut(), "flags=4 lacks disambiguate");
        term.feed(b"\x1b[>3u\x1b[?1002l\x1b[?1000h");
        assert!(!term.forwards_copy_shortcut(), "drag/motion is missing");
    }

    #[test]
    fn keyboard_stack_and_modify_other_keys() {
        let mut term = terminal(10, 5);
        term.feed(b"\x1b[>7u\x1b[?u\x1b[c");
        assert_eq!(replies(&mut term), "\x1b[?7u\x1b[?62;22c");
        assert_eq!(term.keyboard_flags(), 7);
        term.feed(b"\x1b[?1049h\x1b[?u\x1b[>9u\x1b[=6;2u\x1b[=8;3u\x1b[?u");
        term.feed(b"\x1b[=255u\x1b[?u\x1b[?1049l\x1b[?u\x1b[?1049h\x1b[?u");
        assert_eq!(
            replies(&mut term),
            "\x1b[?0u\x1b[?7u\x1b[?31u\x1b[?7u\x1b[?31u"
        );
        assert_eq!(term.keyboard_flags(), 31);
        term.feed(b"\x1b[<u\x1b[?u\x1b[?1049l\x1b[>9u\x1b[<2u\x1b[?u");
        term.feed(b"\x1b[>7u\x1bc\x1b[?u\x1b[?1049h\x1b[?u");
        assert_eq!(replies(&mut term), "\x1b[?0u\x1b[?0u\x1b[?0u\x1b[?0u");
        assert_eq!(term.keyboard_flags(), 0);

        let mut stack = terminal(10, 5);
        for _ in 0..20 {
            stack.feed(b"\x1b[>1u");
        }
        stack.feed(b"\x1b[>3u\x1b[<u\x1b[?u\x1b[<999u\x1b[?u");
        assert_eq!(replies(&mut stack), "\x1b[?1u\x1b[?0u");
        assert_eq!(stack.keyboard_flags(), 0);

        let mut mok = terminal(10, 2);
        assert_eq!(mok.modify_other_keys, 1);
        mok.feed(b"\x1b[?4m");
        assert_eq!(replies(&mut mok), "\x1b[>4;1m");
        mok.feed(b"\x1b[>4;2m\x1b[?4m");
        assert_eq!(mok.modify_other_keys, 2);
        assert_eq!(replies(&mut mok), "\x1b[>4;2m");
        mok.feed(b"\x1b[>4;3m\x1b[>4;1;2m");
        assert_eq!(mok.modify_other_keys, 2);
        mok.feed(b"\x1b[>4m");
        assert_eq!(mok.modify_other_keys, 1);
        mok.feed(b"\x1b[>4;0m");
        assert_eq!(mok.modify_other_keys, 0);
        mok.feed(b"\x1b[>4;2m\x1b[>4n");
        assert_eq!(mok.modify_other_keys, 1);
        mok.feed(b"\x1b[>4;2m\x1bc");
        assert_eq!(mok.modify_other_keys, 1);
    }

    #[test]
    fn cursor_blink_decsuscr_and_dcs_replies() {
        let query = "\x1b[?12$p\x1bP$q q\x1b\\";
        let beam = "\x1b[?12;1$y\x1bP1$r5 q\x1b\\";
        let mut term = terminal(12, 4);
        for byte in query.bytes() {
            term.feed(&[byte]);
        }
        assert_eq!(replies(&mut term), beam);
        term.feed(b"\x1b[?1049h\x1b[?25l\x1b[0 q\x1b[?25h\x1b[?1049l");
        term.feed(b"\x1b[?1049h\x1b[2 q\x1b[?12l");
        term.feed(query.as_bytes());
        term.feed(b"\x1b[?1049l");
        term.feed(query.as_bytes());
        term.feed(b"\x1b[?1049h\x1b[2 q\x1b[?25l\x1b[?1049l");
        term.feed(query.as_bytes());
        assert_eq!(
            replies(&mut term),
            format!("\x1b[?12;2$y\x1bP1$r2 q\x1b\\{beam}{beam}")
        );
        term.feed(b"\x1b[4 q\x1b[?1049h\x1b[1 q\x1b[?1049h\x1b[?1049l");
        term.feed(query.as_bytes());
        assert_eq!(replies(&mut term), "\x1b[?12;2$y\x1bP1$r4 q\x1b\\");
        term.feed(b"\x1b[2;4r\x1bP$qr\x1b\\\x1bP$qzz\x1b\\");
        assert_eq!(replies(&mut term), "\x1bP1$r2;4r\x1b\\\x1bP0$r\x1b\\");
    }

    #[test]
    fn configure_theme_cursor_accent_and_defaults() {
        let mut fresh = terminal(4, 2);
        assert_eq!(fresh.accent, 0x89b4fa);
        assert_eq!(fresh.colors, [None; 259]);
        assert!(fresh.cursor_blink);
        assert_eq!(fresh.modify_other_keys, 1);
        assert!(!fresh.paste_events);
        fresh.feed(b"\x1b[?996n");
        assert_eq!(replies(&mut fresh), "\x1b[?997;1n");

        let mut config = crate::config::Config::default();
        config.theme_mode = crate::config::ThemeMode::Fixed(crate::config::Theme::Latte);
        config.accent = crate::config::Accent::Rgb(0x8839ef);
        config.cursor.shape = CursorShape::Block;
        config.cursor.color = Some(0x123456);
        config.cursor.blink = false;
        let defaults = crate::palette::defaults(&config, crate::config::ColorScheme::Dark);
        let mut term = terminal(8, 3);
        term.configure(&config, crate::config::ColorScheme::Dark);
        assert_eq!(term.accent, 0x8839ef);
        assert_eq!(term.cursor_shape, CursorShape::Block);
        assert!(!term.cursor_blink);
        assert_eq!(term.colors, defaults);
        assert_eq!(term.colors[4], Some(0x1e66f5));
        assert_eq!(term.colors[256], Some(0x4c4f69));
        assert_eq!(term.colors[257], Some(0xeff1f5));
        assert_eq!(term.colors[258], Some(0x123456));

        term.feed(b"\x1b]4;4;#000000\x07\x1b]11;#000000\x07\x1b]12;#000000\x07\x1b[3 q");
        assert_eq!(term.colors[4], Some(0));
        assert_eq!(term.colors[257], Some(0));
        assert_eq!(term.colors[258], Some(0));
        assert_eq!(term.cursor_shape, CursorShape::Underline);
        assert!(term.cursor_blink);

        term.feed(b"\x1b]104;4\x07\x1b]111\x07\x1b]112\x07\x1b[0 q\x1b[?996n");
        assert_eq!(term.colors[4], Some(0x1e66f5));
        assert_eq!(term.colors[257], Some(0xeff1f5));
        assert_eq!(term.colors[258], Some(0x123456));
        assert_eq!(term.cursor_shape, CursorShape::Block);
        assert!(!term.cursor_blink);
        assert_eq!(replies(&mut term), "\x1b[?997;2n");

        term.feed(b"\x1b[5 q\x1b]10;#000000\x07\x1b]12;#ff0000\x07\x1bc");
        assert_eq!(term.colors, defaults);
        assert_eq!(term.colors[256], Some(0x4c4f69));
        assert_eq!(term.colors[258], Some(0x123456));
        assert_eq!(term.cursor_shape, CursorShape::Block);
        assert!(!term.cursor_blink);
        assert_eq!(term.accent, 0x8839ef);
        term.feed(b"\x1b[?996n");
        assert_eq!(replies(&mut term), "\x1b[?997;2n");

        term.feed(b"\x1b[1 q\x1b[!p\x1bP$q q\x1b\\");
        assert_eq!(term.cursor_shape, CursorShape::Block);
        assert!(!term.cursor_blink);
        assert_eq!(replies(&mut term), "\x1bP1$r2 q\x1b\\");

        term.feed(b"\x1b[5 q\x1bc\x1bP$q q\x1b\\");
        assert_eq!(term.cursor_shape, CursorShape::Block);
        assert!(!term.cursor_blink);
        assert_eq!(replies(&mut term), "\x1bP1$r2 q\x1b\\");
    }

    #[test]
    fn runtime_theme_switch_preserves_osc_overrides_and_notifies_mode_2031() {
        let config = crate::config::Config::default();
        let dark = config.resolve_theme(crate::config::ColorScheme::Dark);
        let light = config.resolve_theme(crate::config::ColorScheme::Light);
        let dark_defaults = crate::palette::defaults_for(dark);
        let light_defaults = crate::palette::defaults_for(light);

        let mut term = terminal(8, 3);
        term.configure(&config, crate::config::ColorScheme::Dark);

        // Mode 2031 starts disabled and answers DECRQM.
        term.feed(b"\x1b[?2031$p");
        assert_eq!(replies(&mut term), "\x1b[?2031;2$y");

        // Override palette index 4, background (11), and cursor (12) via OSC.
        // Also override index 1 with the exact same RGB as Mocha default to
        // verify explicit overrides survive even when matching the old default.
        term.feed(b"\x1b]4;1;#f38ba8;4;#112233\x07\x1b]11;#445566\x07\x1b]12;#778899\x07");

        // Enabling Mode 2031 does not emit an unsolicited report immediately.
        term.feed(b"\x1b[?2031h\x1b[?2031$p");
        assert_eq!(replies(&mut term), "\x1b[?2031;1$y");

        // Switching dark -> light updates unoverridden slots, accent, and
        // emits CSI ? 997 ; 2 n.
        assert!(term.apply_theme(light));
        assert_eq!(replies(&mut term), "\x1b[?997;2n");
        assert_eq!(term.accent, light.accent);
        assert_eq!(term.colors[0], light_defaults[0]);
        assert_eq!(term.colors[256], light_defaults[256]);
        // Active OSC overrides remain intact.
        assert_eq!(term.colors[1], Some(0xf38ba8));
        assert_eq!(term.colors[4], Some(0x112233));
        assert_eq!(term.colors[257], Some(0x445566));
        assert_eq!(term.colors[258], Some(0x778899));

        // Re-applying the same theme is a no-op and emits no duplicate report.
        assert!(!term.apply_theme(light));
        assert_eq!(replies(&mut term), "");

        // Resetting overridden slots via OSC 104/111/112 restores the new light defaults.
        term.feed(b"\x1b]104;1;4\x07\x1b]111\x07\x1b]112\x07\x1b[?996n");
        assert_eq!(term.colors[1], light_defaults[1]);
        assert_eq!(term.colors[4], light_defaults[4]);
        assert_eq!(term.colors[257], light_defaults[257]);
        assert_eq!(term.colors[258], light_defaults[258]);
        assert_eq!(replies(&mut term), "\x1b[?997;2n");

        // Switching back light -> dark updates all slots now that overrides were cleared.
        assert!(term.apply_theme(dark));
        assert_eq!(term.colors, dark_defaults);
        assert_eq!(term.accent, dark.accent);
        assert_eq!(replies(&mut term), "\x1b[?997;1n");

        // Disabling Mode 2031 or soft reset silences notifications.
        term.feed(b"\x1b[?2031l\x1b[?2031$p");
        assert_eq!(replies(&mut term), "\x1b[?2031;2$y");
        assert!(term.apply_theme(light));
        assert_eq!(replies(&mut term), "");

        term.feed(b"\x1b[?2031h\x1b[!p\x1b[?2031$p");
        assert_eq!(replies(&mut term), "\x1b[?2031;2$y");
        assert!(term.apply_theme(dark));
        assert_eq!(replies(&mut term), "");
    }

    #[test]
    fn cursor_restores_origin_and_respects_new_margins() {
        for (save, restore) in [
            ("\x1b7", "\x1b8"),
            ("\x1b[s", "\x1b[u"),
            ("\x1b[?1048h", "\x1b[?1048l"),
        ] {
            let mut term = terminal(4, 5);
            term.feed(format!("\x1b[2;3r{save}\x1b[?6h{restore}\x1b[6n\x1b[H").as_bytes());
            assert_eq!(replies(&mut term), "\x1b[1;1R");
            assert_eq!(term.cursor(), Some((0, 0)));
            term.feed(format!("\x1b[?6h{save}\x1b[?6l\x1b[3;5r{restore}\x1b[6n").as_bytes());
            assert_eq!(term.cursor(), Some((0, 2)));
            assert_eq!(replies(&mut term), "\x1b[1;1R");
        }
    }

    #[test]
    fn cursor_boundaries_origin_and_restore_after_resize() {
        let mut one = terminal(1, 1);
        one.feed(b"a");
        assert_eq!(one.cursor(), Some((0, 0)));
        assert_eq!(line(&one, 0), "a");
        one.feed(b"b\x1b[6n");
        assert_eq!(line(&one, 0), "b");
        assert_eq!(one.cursor(), Some((0, 0)));
        assert_eq!(replies(&mut one), "\x1b[1;1R");

        let mut term = terminal(4, 4);
        term.feed(b"\x1b[2;3r\x1b[?6h");
        assert_eq!(term.cursor(), Some((0, 1)));
        term.feed(b"\x1b[99;99H\x1b[6n");
        assert_eq!(term.cursor(), Some((3, 2)));
        assert_eq!(replies(&mut term), "\x1b[2;4R");
        term.feed(b"\x1b[99A");
        assert_eq!(term.cursor(), Some((3, 1)));
        term.feed(b"\x1b[99D");
        assert_eq!(term.cursor(), Some((0, 1)));
        term.feed(b"\x1b[99B");
        assert_eq!(term.cursor(), Some((0, 2)));
        term.feed(b"\x1b[99C");
        assert_eq!(term.cursor(), Some((3, 2)));
        term.feed(b"\x1b[?6l");
        assert_eq!(term.cursor(), Some((0, 0)));
        term.feed(b"\x1b[99;99H");
        assert_eq!(term.cursor(), Some((3, 3)));

        let mut saved = terminal(5, 3);
        saved.feed(b"\x1b[3;5H\x1b7");
        assert_eq!(saved.cursor(), Some((4, 2)));
        saved.resize(window(5, 1));
        assert_eq!(saved.cursor(), Some((4, 0)));
        saved.feed(b"\x1b8");
        assert_eq!(saved.cursor(), Some((4, 0)));

        let mut hidden = terminal(4, 2);
        hidden.feed(b"\x1b[?25l\x1b[!p");
        assert_eq!(hidden.cursor(), Some((0, 0)));
    }

    #[test]
    fn osc52_copies_large_split_utf8_text_without_echoing_or_answering_queries() {
        use base64::prelude::{BASE64_STANDARD, Engine as _};

        let text = "远程 Helix 全文\n".repeat(2048);
        let body = format!(";c;{}\x1b", BASE64_STANDARD.encode(&text));
        let mut term = terminal(10, 3);
        let mut copies = Vec::new();
        for bytes in [
            b"\x1b]5".as_slice(),
            b"2",
            body.as_bytes(),
            b"\\\x1b]52;c;?\x07\x1b]52;c;eGg=\x07",
        ] {
            term.feed_with_clipboard(bytes, true, |event, _| {
                let ClipboardEvent::Copy { text, primary } = event else {
                    panic!("unexpected paste event")
                };
                copies.push((text, primary));
            });
        }
        assert_eq!(copies, vec![(text, false), ("xh".into(), false)]);
        assert_eq!(replies(&mut term), "");
        assert_eq!(term.cursor(), Some((0, 0)));
    }

    #[test]
    fn paste_events_and_feed_with_clipboard() {
        fn run(term: &mut Terminal, bytes: &[u8], calls: &mut Vec<(Option<Vec<u8>>, bool)>) {
            term.feed_with_clipboard(bytes, true, |event, replies| {
                let ClipboardEvent::Paste(payload, mode) = event else {
                    panic!("unexpected copy")
                };
                calls.push((payload.map(|bytes| bytes.to_vec()), mode));
                replies.extend_from_slice(b"!");
            });
        }

        let mut term = terminal(10, 3);
        let mut calls = Vec::new();
        run(&mut term, b"\x1b]5522;secret\x07", &mut calls);
        assert_eq!(calls, vec![(Some(b"secret".to_vec()), false)]);
        assert_eq!(replies(&mut term), "!");
        calls.clear();

        run(&mut term, b"\x1b[?5522$p", &mut calls);
        assert_eq!(replies(&mut term), "\x1b[?5522;2$y");
        run(
            &mut term,
            b"\x1b[?5522h\x1b]5522;a;b\x1b\\\x1b[6n",
            &mut calls,
        );
        assert_eq!(calls, vec![(Some(b"a;b".to_vec()), true)]);
        assert_eq!(replies(&mut term), "!\x1b[1;1R");
        calls.clear();

        // Disabling and immediately re-enabling in one chunk still revokes.
        run(&mut term, b"\x1b[?5522l\x1b[?5522h\x1b[?5522$p", &mut calls);
        assert_eq!(calls, vec![(None, false)]);
        assert_eq!(replies(&mut term), "!\x1b[?5522;1$y");
        assert!(term.paste_events);
        calls.clear();

        run(&mut term, b"\x1bc\x1b[?5522$p", &mut calls);
        assert_eq!(calls, vec![(None, false)]);
        assert_eq!(replies(&mut term), "!\x1b[?5522;2$y");
        calls.clear();

        run(&mut term, b"\x1b[?5522h\x1b[!p\x1b[?5522$p", &mut calls);
        assert_eq!(calls, vec![(None, false)]);
        assert_eq!(replies(&mut term), "!\x1b[?5522;2$y");
        calls.clear();

        run(&mut term, b"\x1b]5522;\x07\x1b]5522\x07", &mut calls);
        assert_eq!(
            calls,
            vec![(Some(Vec::new()), false), (Some(Vec::new()), false)]
        );
        term.feed(b"\x1b]5522;ignored\x07");
        assert_eq!(calls.len(), 2);
    }

    #[test]
    fn graphics_cursor_wrap_clear_alt_and_resize() {
        let red = b"\x1b_Ga=T,f=24,i=42,s=1,v=1,C=1;/wAA\x1b\\";
        let mut term = terminal(10, 5);
        term.feed(red);
        let _ = replies(&mut term);
        assert!(term.graphics().has_absolute());
        term.feed(b"\x1b[2;4H\x1b_Ga=p,i=42,q=2,c=7,r=2\x1b\\\x1b[6n");
        term.feed(b"\x1b_Ga=p,i=42,q=2,C=1,c=10,r=5\x1b\\\x1b[6n");
        assert_eq!(replies(&mut term), "\x1b[4;1R\x1b[4;1R");
        assert_eq!(term.view(), 0);

        term.feed(b"\x1b[?1049h");
        assert!(!term.graphics().has_absolute());
        term.feed(red);
        assert!(term.graphics().has_absolute());
        term.feed(b"\x1b[2J");
        assert!(!term.graphics().has_absolute());
        term.feed(b"\x1b[?1049l");
        assert!(term.graphics().has_absolute());
        term.feed(b"\x1b[2J");
        assert!(!term.graphics().has_absolute());
        term.feed(red);
        assert!(term.graphics().has_absolute());
        term.graphics_mut().cancel();
        term.feed(b"\x1bc");
        assert!(!term.graphics().has_absolute());

        let mut small = terminal(5, 2);
        small.feed(red);
        small.feed(b"\r\n\n");
        assert!(small.graphics().has_absolute());
        assert_eq!(small.view(), 0);
        small.feed(b"\x1b[3J");
        assert!(!small.graphics().has_absolute());

        let mut fixed = terminal(5, 3);
        fixed.feed(b"abcdefgh");
        fixed.feed(red);
        fixed.resize(window(10, 3));
        assert_eq!(line(&fixed, 0), "abcde");
        assert!(fixed.row(0).wrapped);
        assert_eq!(line(&fixed, 1), "fgh");
    }

    #[test]
    fn cell_width_matches_unicode_width_for_all_scalars() {
        for cp in 0..=0x10FFFFu32 {
            let Some(ch) = char::from_u32(cp) else {
                continue;
            };
            let expected = if cp < 0x80 || ch == PLACEHOLDER || cp == 0xad {
                1
            } else {
                match ch.width() {
                    Some(width) => width.min(2) as u8,
                    None => 0,
                }
            };
            let actual = cell_width(ch);
            if actual != expected {
                panic!("U+{cp:04X}: cell_width={actual}, expected={expected}");
            }
        }
        for ch in [
            '你', '好', '，', '。', '「', '」', '【', '】', '！', '？', 'Ａ', 'あ', 'ア', '한',
        ] {
            assert_eq!(cell_width(ch), 2, "U+{:04X}", ch as u32);
            assert!(wide_two(ch as u32), "U+{:04X}", ch as u32);
        }
    }

    fn assert_same_terminal(a: &mut Terminal, b: &mut Terminal, rows: usize) {
        assert_eq!(a.mode, b.mode);
        assert_eq!(a.cursor(), b.cursor());
        assert_eq!(a.cursor_shape, b.cursor_shape);
        assert_eq!(a.cursor_blink, b.cursor_blink);
        assert_eq!(a.reverse, b.reverse);
        assert_eq!(a.title, b.title);
        assert_eq!(a.colors, b.colors);
        assert_eq!(a.accent, b.accent);
        assert_eq!(a.keyboard_flags(), b.keyboard_flags());
        assert_eq!(a.modify_other_keys, b.modify_other_keys);
        assert_eq!(a.paste_events, b.paste_events);
        assert_eq!(a.view(), b.view());
        assert_eq!(a.screen().grid.history_len(), b.screen().grid.history_len());
        for y in 0..rows {
            assert_eq!(a.row(y), b.row(y), "visible row {y}");
        }
        a.scroll(i32::MAX);
        b.scroll(i32::MAX);
        assert_eq!(a.view(), b.view());
        for y in 0..rows {
            assert_eq!(a.row(y), b.row(y), "top row {y}");
        }
        a.scroll(i32::MIN);
        b.scroll(i32::MIN);
        assert_eq!(a.view(), b.view());
        assert_eq!(a.take_replies(), b.take_replies());
    }

    #[test]
    fn text_batch_matches_byte_feed_across_modes() {
        const LONG: &str = "一二三四五六七八九十甲乙丙丁戊己庚辛壬癸，。！？「」【】\
            一二三四五六七八九十甲乙丙丁戊己庚辛壬癸，。！？「」【】\
            一二三四五六七八九十甲乙丙丁戊己庚辛壬癸，。！？「」【】\
            一二三四五六七八九十甲乙丙丁戊己庚辛壬癸，。！？「」【】";
        let samples = [
            "你好，世界。",
            "中文标点：！？「」【】〔〕《》〈〉",
            "abcdef中文123",
            "a中b文c，d。e",
            "😀👨‍👩‍👧‍👦👍🏽🇺🇸",
            "e\u{301}\u{302}界\u{3099}\u{915}\u{93e}",
            "\u{10eeee}\u{305}\u{10eeee}",
            LONG,
        ];
        let prefixes = [
            "",
            "\x1b[?7l",
            "\x1b[4h",
            "\x1b(0",
            "\x1bN",
            "\x1b[2;3r\x1b[?6h",
            "\x1b[1;4H",
            "\x1b[1;5H",
            "中\x1b[1;2H",
            "中\x1b[1;2H\x1b[?7l",
        ];
        let tail = "\x1b[2b\x1b[6n";
        for prefix in prefixes {
            for sample in samples {
                let mut whole = terminal(5, 3);
                let mut split = terminal(5, 3);
                whole.feed(prefix.as_bytes());
                split.feed(prefix.as_bytes());
                whole.feed(sample.as_bytes());
                for byte in sample.as_bytes() {
                    split.feed(std::slice::from_ref(byte));
                }
                whole.feed(tail.as_bytes());
                for byte in tail.as_bytes() {
                    split.feed(std::slice::from_ref(byte));
                }
                assert_same_terminal(&mut whole, &mut split, 3);
            }
        }
    }

    #[test]
    fn batch_and_byte_feed_match_through_resize_and_history() {
        let stream = concat!(
            "主屏一行\r\n主屏二行，标点。\r\n主屏三行\r\n",
            "主屏四行\r\n主屏五行😀\r\n主屏六行「结束」\r\n",
            "\x1b[?1049h\x1b[2J\x1b[H",
            "\x1b[31m你好，世界。\x1b[0m",
            "abc中文标点：！？「」【】",
            "\r\n😀👨‍👩‍👧‍👦👍🏽🇺🇸",
            "e\u{301}\u{302}界\u{3099}\x1b[?7lABC中文",
            "\x1b[?7h\x1b[4h插入\x1b[4l",
            "\x1b[2;3H\x1b[1;32m重叠中\x1b[0m\x1b[2K\x1b[2J",
            "\x1b[2;4r\x1b[2;1H\n\n\n",
            "\x1b[r\x1b[?1049l",
            "主屏尾部，中文😀\x1b[6n\x1b[?2004$p",
        );
        let mut whole = terminal(16, 4);
        let mut split = terminal(16, 4);
        whole.feed(stream.as_bytes());
        for byte in stream.as_bytes() {
            split.feed(std::slice::from_ref(byte));
        }
        assert_same_terminal(&mut whole, &mut split, 4);
        for (cols, rows) in [(11, 4), (7, 3), (18, 5), (9, 2), (16, 4)] {
            whole.resize(window(cols, rows));
            split.resize(window(cols, rows));
            assert_same_terminal(&mut whole, &mut split, usize::from(rows));
        }
    }

    #[test]
    fn wide_events_match_byte_feed_on_narrow_rows() {
        let text = "中文，。あア한Ａ!x🙂".repeat(4);
        for cols in 1..=5u16 {
            for prefix in ["", "\x1b[?7l", "\x1b[4h", "\x1bN"] {
                let mut whole = terminal(cols, 4);
                let mut split = terminal(cols, 4);
                whole.feed(prefix.as_bytes());
                split.feed(prefix.as_bytes());
                whole.feed(text.as_bytes());
                for byte in text.as_bytes() {
                    split.feed(std::slice::from_ref(byte));
                }
                assert_same_terminal(&mut whole, &mut split, 4);
            }
        }
    }

    #[test]
    fn ascii_line_fast_path_matches_split_and_fallback() {
        let cases: [(&[u8], u16, u16); 10] = [
            (b"one\r\ntwo\r\nthree\r\n", 5, 3),
            (b"\x1b[31mred\r\n\x1b[0m\x1b[1;34mblue\r\n\x1b[0m", 8, 3),
            (b"abcdef\r\nxy\r\n", 4, 3),
            (b"abcd\r\n", 4, 2),
            (b"a\r\nb\r\n", 1, 3),
            (b"\x1b[?7labcdef\r\nxy\r\n", 4, 3),
            (b"\x1b[20hone\r\ntwo\r\n\x1b[20l", 5, 2),
            (b"\x1b[2;3r\x1b[?6h1\r\n2\r\n3\r\n4\r\n\x1b[r5\r\n", 4, 4),
            (b"main\r\n\x1b[?1049h1\r\n2\r\n3\r\n\x1b[?1049lc\r\n", 4, 3),
            (
                b"\x1b[4hab\r\ncd\x1b[4l\x1b(0q\r\n\x1b(B\x1b)0\x1bNab\r\n",
                4,
                3,
            ),
        ];
        for (stream, cols, rows) in cases {
            let (mut whole, mut split) = (terminal(cols, rows), terminal(cols, rows));
            whole.feed(stream);
            for byte in stream {
                split.feed(std::slice::from_ref(byte));
            }
            assert_same_terminal(&mut whole, &mut split, usize::from(rows));
        }
        let mut rep = terminal(5, 3);
        rep.feed(b"ab\r\n\x1b[2bX\r\n");
        assert_eq!(line(&rep, 1), "bbX");
        let mut sel = terminal(4, 2);
        sel.feed(b"a\r\nb\r\n");
        sel.start_selection(0, 0);
        sel.update_selection(0, 0);
        sel.feed(b"c\r\n");
        assert_eq!(sel.selection_bounds(), None);
        assert_eq!(line(&sel, 0), "c");
        let red = b"\x1b_Ga=T,f=24,i=42,s=1,v=1,C=1;/wAA\x1b\\";
        let mut graphics = terminal(5, 2);
        graphics.feed(red);
        graphics.feed(b"ab\r\ncd\r\n");
        let mut graphics_split = terminal(5, 2);
        graphics_split.feed(red);
        for byte in b"ab\r\ncd\r\n" {
            graphics_split.feed(std::slice::from_ref(byte));
        }
        assert_same_terminal(&mut graphics, &mut graphics_split, 2);
        assert_eq!(
            graphics.graphics().has_absolute(),
            graphics_split.graphics().has_absolute()
        );
        assert_eq!(
            graphics.graphics().is_empty(),
            graphics_split.graphics().is_empty()
        );
    }

    #[test]
    fn mixed_ascii_wide_wrap_matches_byte_feed() {
        let cases: [(&[u8], u16, u16); 11] = [
            ("abcd中文字符测试".as_bytes(), 5, 4),
            ("abcd中文字".as_bytes(), 4, 4),
            ("ab中文字符".as_bytes(), 2, 5),
            ("中a文b字c，。！？\r\nx中y文\r\n".as_bytes(), 3, 5),
            ("\x1b[?7labcd中文字符".as_bytes(), 5, 3),
            ("\x1b[4habcd中文字\x1b[4l".as_bytes(), 5, 3),
            ("\x1b)0\x1bNab中文cd\x1b[0m".as_bytes(), 4, 4),
            (
                "\x1b[31mab\x1b[0m中\x1b[1;34m文\x1b[0m字\r\n".as_bytes(),
                5,
                4,
            ),
            ("abcd中\x1b[2bX".as_bytes(), 5, 4),
            (
                "\x1b[2;3r\x1b[?6habcd中文字\r\n1中文\r\n\x1b[r".as_bytes(),
                4,
                4,
            ),
            ("main\x1b[?1049habcd中文字\x1b[?1049l尾".as_bytes(), 5, 3),
        ];
        for (stream, cols, rows) in cases {
            let (mut whole, mut split) = (terminal(cols, rows), terminal(cols, rows));
            whole.feed(stream);
            for byte in stream {
                split.feed(std::slice::from_ref(byte));
            }
            assert_same_terminal(&mut whole, &mut split, usize::from(rows));
        }

        let mut one_col_left = terminal(5, 3);
        one_col_left.feed(b"abcd");
        one_col_left.feed("中文字".as_bytes());
        assert_eq!(line(&one_col_left, 0), "abcd");
        assert!(one_col_left.row(0).wrapped);
        assert_eq!(line(&one_col_left, 1), "中文");
        assert!(one_col_left.row(1).wrapped);
        assert_eq!(line(&one_col_left, 2), "字");
        assert_eq!(one_col_left.cursor(), Some((2, 2)));

        let mut pending = terminal(4, 3);
        pending.feed(b"abcd");
        pending.feed("中文字".as_bytes());
        assert!(pending.row(0).wrapped);
        assert_eq!(line(&pending, 1), "中文");
        assert!(pending.row(1).wrapped);
        assert_eq!(line(&pending, 2), "字");
        assert_eq!(pending.cursor(), Some((2, 2)));

        let mut selected = terminal(5, 3);
        selected.feed(b"abcd");
        selected.start_selection(0, 0);
        selected.update_selection(1, 0);
        selected.feed("中文字".as_bytes());
        assert_eq!(selected.selection_bounds(), None);

        let red = b"\x1b_Ga=T,f=24,i=42,s=1,v=1,C=1;/wAA\x1b\\";
        let mut graphics = terminal(5, 2);
        graphics.feed(red);
        graphics.feed(b"abcd");
        graphics.feed("中文字".as_bytes());
        let mut graphics_split = terminal(5, 2);
        graphics_split.feed(red);
        graphics_split.feed(b"abcd");
        for byte in "中文字".as_bytes() {
            graphics_split.feed(std::slice::from_ref(byte));
        }
        assert_same_terminal(&mut graphics, &mut graphics_split, 2);
        assert_eq!(
            graphics.graphics().has_absolute(),
            graphics_split.graphics().has_absolute()
        );
        assert_eq!(
            graphics.graphics().is_empty(),
            graphics_split.graphics().is_empty()
        );
    }

    #[test]
    fn long_wide_nonfirst_row_odd_cols_and_two_col_ascii_wrap() {
        let text = "中文字符测试".repeat(20);
        let stream = format!("ab\r\n{text}");
        for (cols, rows, first_row, last_row, cursor) in [
            (3u16, 121usize, "中", 120usize, (2usize, 120usize)),
            (5, 61, "中文", 60, (4, 60)),
            (7, 41, "中文字", 40, (6, 40)),
        ] {
            let (mut whole, mut split) = (terminal(cols, rows as u16), terminal(cols, rows as u16));
            whole.feed(stream.as_bytes());
            for byte in stream.as_bytes() {
                split.feed(std::slice::from_ref(byte));
            }
            assert_same_terminal(&mut whole, &mut split, rows);
            assert_eq!(line(&whole, 0), "ab");
            assert_eq!(line(&whole, 1), first_row);
            assert!(whole.row(1).wrapped);
            assert!(whole.row(last_row - 1).wrapped);
            assert!(!whole.row(last_row).wrapped);
            assert_eq!(whole.cursor(), Some(cursor));
        }

        let ascii = b"ab\r\nabc\r\ndef\r\n";
        let (mut whole, mut split) = (terminal(2, 6), terminal(2, 6));
        whole.feed(ascii);
        for byte in ascii {
            split.feed(std::slice::from_ref(byte));
        }
        assert_same_terminal(&mut whole, &mut split, 6);
        assert_eq!(line(&whole, 0), "ab");
        assert_eq!(line(&whole, 1), "ab");
        assert!(whole.row(1).wrapped);
        assert_eq!(line(&whole, 2), "c");
        assert_eq!(line(&whole, 3), "de");
        assert!(whole.row(3).wrapped);
        assert_eq!(line(&whole, 4), "f");
        assert_eq!(whole.cursor(), Some((0, 5)));
    }

    #[test]
    fn compact_mixed_emoji_stays_deferred_until_combining() {
        let mut plain = terminal(12, 2);
        plain.feed("AB中文😀😀".as_bytes());
        assert_eq!(plain.cursor(), Some((10, 0)));
        assert!(plain.screen().grid.live_is_deferred(0));
        assert_eq!(line(&plain, 0), "AB中文😀😀");
        let row = plain.row(0);
        assert_eq!(row.cells[2].ch, '中');
        assert_eq!(row.cells[2].width, 2);
        assert_eq!(row.cells[6].ch, '😀');
        assert_eq!(row.cells[6].width, 2);
        assert_eq!(row.cells[7].width, 0);
        assert_eq!(row.cells[8].ch, '😀');
        assert_eq!(row.cells[8].width, 2);
        assert_eq!(row.cells[9].width, 0);

        let mut combined = terminal(12, 2);
        combined.feed("AB中文😀😀".as_bytes());
        assert!(combined.screen().grid.live_is_deferred(0));
        combined.feed("\u{301}".as_bytes());
        assert!(!combined.screen().grid.live_is_deferred(0));
        let row = combined.row(0);
        assert_eq!(row.cells[8].ch, '😀');
        assert_eq!(row.cells[8].extra, "\u{301}");
        assert_eq!(row.cells[8].width, 2);
        assert_eq!(row.cells[6].extra, "");
        assert_eq!(line(&combined, 0), "AB中文😀😀\u{301}");
        assert_eq!(combined.cursor(), Some((10, 0)));

        let mut ascii = terminal(12, 2);
        ascii.feed("hello😀".as_bytes());
        assert!(ascii.screen().grid.live_is_deferred(0));
        assert_eq!(ascii.cursor(), Some((7, 0)));
        ascii.feed("\u{301}".as_bytes());
        assert!(!ascii.screen().grid.live_is_deferred(0));
        assert_eq!(ascii.row(0).cells[5].extra, "\u{301}");
        assert_eq!(line(&ascii, 0), "hello😀\u{301}");
    }

    #[test]
    fn compact_mixed_lookback_handles_wrap_skin_zwj_and_extra_limit() {
        let mut wrap = terminal(10, 2);
        wrap.feed("AB中文😀😀".as_bytes());
        assert!(wrap.screen().grid.live_is_deferred(0));
        assert_eq!(wrap.cursor(), Some((9, 0)));
        wrap.feed("\u{301}".as_bytes());
        assert!(!wrap.screen().grid.live_is_deferred(0));
        assert_eq!(wrap.row(0).cells[8].extra, "\u{301}");
        assert_eq!(line(&wrap, 0), "AB中文😀😀\u{301}");
        assert_eq!(wrap.cursor(), Some((9, 0)));

        let mut skin = terminal(12, 2);
        skin.feed("AB中文👍🏽".as_bytes());
        assert!(!skin.screen().grid.live_is_deferred(0));
        let row = skin.row(0);
        assert_eq!(row.cells[6].ch, '👍');
        assert_eq!(row.cells[6].extra, "🏽");
        assert_eq!(row.cells[6].width, 2);
        assert_eq!(row.cells[7].width, 0);
        assert_eq!(line(&skin, 0), "AB中文👍🏽");
        assert_eq!(skin.cursor(), Some((8, 0)));

        let mut zwj = terminal(12, 2);
        zwj.feed("AB中文a\u{200d}\u{1f600}".as_bytes());
        assert!(!zwj.screen().grid.live_is_deferred(0));
        let row = zwj.row(0);
        assert_eq!(row.cells[6].ch, 'a');
        assert_eq!(row.cells[6].extra, "\u{200d}😀");
        assert_eq!(row.cells[6].width, 1);
        assert_eq!(line(&zwj, 0), "AB中文a\u{200d}😀");
        assert_eq!(zwj.cursor(), Some((7, 0)));

        let mut full = terminal(12, 2);
        full.feed("AB中文e\u{301}\u{302}\u{303}\u{304}".as_bytes());
        assert!(!full.screen().grid.live_is_deferred(0));
        let row = full.row(0);
        assert_eq!(row.cells[6].ch, 'e');
        assert_eq!(row.cells[6].extra, "\u{301}\u{302}\u{303}");
        assert_eq!(line(&full, 0), "AB中文e\u{301}\u{302}\u{303}");
        assert_eq!(full.cursor(), Some((7, 0)));
    }
}
