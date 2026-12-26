//! Scrollback-aware terminal grid.
//!
//! Live rows keep default blanks, plain default-style ASCII as compact
//! deferred bytes, and default-style compact mixed ASCII/double-width chars,
//! expanding to a `Row` only on demand. Full-screen upward scrolls move rows
//! through a bounded compact history ring; viewport-relative reads (`row`)
//! decode only the visible history window into a small cache, while editing
//! methods always target the live screen. Each live row carries a lazily
//! allocated globally unique stamp for renderers.

use std::cell::{Cell as StampCell, OnceCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use unicode_width::UnicodeWidthChar;

use crate::model::{Cell, Extra, Row, Style};

static NEXT_STAMP: AtomicU64 = AtomicU64::new(1);
const HOLE: u8 = 0x80;
/// Minimum consecutive default-style wide glyphs before a cleared,
/// previously non-empty Rich row switches to deferred wide storage; shorter
/// runs stay on the rich path.
const WIDE_DEFER_MIN: usize = 8;
/// Minimum consecutive wide glyphs to switch a fresh, empty Ascii row to
/// compact wide/mixed storage; two-glyph Chinese runs commonly mix with
/// following ASCII text.
const WIDE_DEFER_MIN_ASCII: usize = 2;
/// Cap retained spare history buffers so old oversized allocations are not
/// kept alive after a mismatched history replacement.
const HISTORY_SPARE_MAX_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StyleRun {
    end: usize,
    style: Style,
}

#[derive(Default, Debug)]
struct StyleRuns(Vec<StyleRun>);

impl StyleRuns {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn clear(&mut self) {
        self.0.clear();
    }

    fn as_slice(&self) -> &[StyleRun] {
        &self.0
    }

    fn capacity_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(
            self.0
                .capacity()
                .saturating_mul(std::mem::size_of::<StyleRun>()),
        )
    }

    fn clip(&mut self, len: usize) {
        if len == 0 {
            self.0.clear();
            return;
        }
        let Some(pos) = self.0.iter().position(|run| run.end >= len) else {
            return;
        };
        self.0[pos].end = len;
        self.0.truncate(pos + 1);
    }

    fn append(&mut self, old_len: usize, new_len: usize, style: Style) {
        if old_len == 0 {
            self.0.clear();
        } else if self.0.is_empty() {
            self.0.push(StyleRun {
                end: old_len,
                style: Style::default(),
            });
        } else {
            debug_assert_eq!(self.0.last().expect("nonempty").end, old_len);
        }
        if let Some(last) = self.0.last_mut()
            && last.style == style
        {
            last.end = new_len;
        } else {
            self.0.push(StyleRun {
                end: new_len,
                style,
            });
        }
    }
}

fn has_style_runs(runs: &Option<Box<StyleRuns>>) -> bool {
    runs.as_ref().is_some_and(|runs| !runs.is_empty())
}

fn clip_ascii(bytes: &mut Vec<u8>, runs: &mut Option<Box<StyleRuns>>, cols: usize) {
    if bytes.len() > cols {
        bytes.truncate(cols);
    }
    match runs.as_deref_mut() {
        Some(runs) if !runs.is_empty() => runs.clip(cols),
        _ => trim_ascii_holes(bytes),
    }
}

pub struct Grid {
    pub cols: usize,
    pub rows: usize,
    /// Lines scrolled up into history; zero shows the live screen.
    view: usize,
    visible: VecDeque<LiveRow>,
    history: VecDeque<Saved>,
    /// A single spare history buffer reused across mismatched slot kinds.
    history_spare: Option<Saved>,
    /// Minimum width proven to fit every history row for the width-only resize
    /// fast path; cleared whenever history can change.
    history_fit_width: Option<usize>,
    history_limit: usize,
    /// Decoded history rows for the current viewport window (at most `rows`).
    cache: Vec<Row>,
    /// Shared all-blank row for deferred blank live rows.
    blank: Row,
}

fn blank_cell(style: Style) -> Cell {
    Cell {
        style,
        ..Cell::default()
    }
}

fn is_blank(cell: &Cell) -> bool {
    cell.ch == ' '
        && cell.extra.is_empty()
        && cell.width == 1
        && cell.style == Style::default()
        && !cell.explicit_space
}

fn used_to(row: &Row, end: usize) -> usize {
    let mut end = end.min(row.cells.len());
    while end > 0 && is_blank(&row.cells[end - 1]) {
        end -= 1;
    }
    end
}

/// Number of columns up to the last non-blank cell.
fn used(row: &Row) -> usize {
    used_to(row, row.cells.len())
}

fn ascii_used(bytes: &[u8]) -> usize {
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == HOLE {
        end -= 1;
    }
    end
}

fn trim_ascii_holes(bytes: &mut Vec<u8>) {
    let end = ascii_used(bytes);
    bytes.truncate(end);
}

fn push_ascii_cells(cells: &mut Vec<Cell>, bytes: &[u8]) {
    for &byte in bytes {
        if byte == HOLE {
            cells.push(Cell::default());
        } else {
            let ch = byte as char;
            cells.push(Cell {
                ch,
                extra: Default::default(),
                width: 1,
                style: Style::default(),
                explicit_space: ch == ' ',
            });
        }
    }
}

fn push_ascii_text(cells: &mut Vec<Cell>, bytes: &[u8], runs: Option<&StyleRuns>, cols: usize) {
    let count = bytes.len().min(cols);
    let Some(runs) = runs.filter(|runs| !runs.is_empty()) else {
        push_ascii_cells(cells, &bytes[..count]);
        return;
    };
    let runs = runs.as_slice();
    let mut run_idx = 0;
    let mut run_end = runs[0].end;
    let mut style = runs[0].style;
    for (i, &byte) in bytes[..count].iter().enumerate() {
        debug_assert_ne!(byte, HOLE, "styled ASCII must not contain HOLE");
        while i >= run_end && run_idx + 1 < runs.len() {
            run_idx += 1;
            run_end = runs[run_idx].end;
            style = runs[run_idx].style;
        }
        let ch = byte as char;
        cells.push(Cell {
            ch,
            extra: Default::default(),
            width: 1,
            style,
            explicit_space: ch == ' ',
        });
    }
}

fn expand_ascii(bytes: &[u8], runs: Option<&StyleRuns>, wrapped: bool, cols: usize) -> Row {
    let mut cells = Vec::with_capacity(cols);
    push_ascii_text(&mut cells, bytes, runs, cols);
    cells.resize_with(cols, Cell::default);
    Row { cells, wrapped }
}

fn append_styled_ascii(
    bytes: &mut Vec<u8>,
    runs: &mut Option<Box<StyleRuns>>,
    expanded: &mut OnceCell<Row>,
    stamp: &StampCell<Option<u64>>,
    input: &[u8],
    style: Style,
) {
    let old_len = bytes.len();
    let new_len = old_len + input.len();
    let runs = runs.get_or_insert_with(|| Box::new(StyleRuns::default()));
    runs.append(old_len, new_len, style);
    bytes.extend_from_slice(input);
    if let Some(row) = expanded.get_mut() {
        let cols = row.cells.len();
        write_ascii_rich(row, cols, old_len, input, input.len(), style);
    }
    stamp.set(None);
}

fn push_compact_cells(cells: &mut Vec<Cell>, chars: &[char], cols: usize) {
    for &ch in chars {
        if ch.is_ascii() {
            if cells.len() >= cols {
                break;
            }
            cells.push(Cell {
                ch,
                extra: Default::default(),
                width: 1,
                style: Style::default(),
                explicit_space: ch == ' ',
            });
        } else {
            if cells.len() + 2 > cols {
                break;
            }
            cells.push(Cell {
                ch,
                extra: Default::default(),
                width: 2,
                style: Style::default(),
                explicit_space: ch == ' ',
            });
            cells.push(Cell {
                ch: ' ',
                extra: Default::default(),
                width: 0,
                style: Style::default(),
                explicit_space: false,
            });
        }
    }
}

fn expand_compact(chars: &[char], wrapped: bool, cols: usize) -> Row {
    let mut cells = Vec::with_capacity(cols);
    push_compact_cells(&mut cells, chars, cols);
    cells.resize_with(cols, Cell::default);
    Row { cells, wrapped }
}

fn clip_compact(chars: &mut Vec<char>, used: &mut usize, cols: usize) {
    if *used <= cols {
        return;
    }
    let len = chars.len();
    if *used == len * 2 {
        chars.truncate(cols / 2);
        *used = chars.len() * 2;
        return;
    }
    if *used == len {
        chars.truncate(cols);
        *used = chars.len();
        return;
    }
    let mut width = 0;
    let mut keep = 0;
    for &ch in chars.iter() {
        let w = if ch.is_ascii() { 1 } else { 2 };
        if width + w > cols {
            break;
        }
        width += w;
        keep += 1;
    }
    chars.truncate(keep);
    *used = width;
}

/// Deferred live row: compact ASCII bytes (`HOLE` marks unprinted blanks,
/// ordinary spaces are explicit printed spaces), deferred default-style
/// compact chars (ASCII is one column, non-ASCII two), or an authoritative rich row.
enum LiveRow {
    Ascii {
        bytes: Vec<u8>,
        runs: Option<Box<StyleRuns>>,
        wrapped: bool,
        expanded: OnceCell<Row>,
        stamp: StampCell<Option<u64>>,
    },
    Wide {
        chars: Vec<char>,
        used: usize,
        wrapped: bool,
        expanded: OnceCell<Row>,
        stamp: StampCell<Option<u64>>,
    },
    Rich {
        row: Row,
        /// Conservative upper bound on non-default-blank content; trailing
        /// cells at and beyond this index are guaranteed blank.
        dirty_end: usize,
        stamp: StampCell<Option<u64>>,
    },
}

impl LiveRow {
    fn blank() -> Self {
        LiveRow::Ascii {
            bytes: Vec::new(),
            runs: None,
            wrapped: false,
            expanded: OnceCell::new(),
            stamp: StampCell::new(None),
        }
    }

    fn stamp_cell(&self) -> &StampCell<Option<u64>> {
        match self {
            LiveRow::Ascii { stamp, .. }
            | LiveRow::Wide { stamp, .. }
            | LiveRow::Rich { stamp, .. } => stamp,
        }
    }

    fn stamp(&self) -> Option<u64> {
        if let Some(stamp) = self.stamp_cell().get() {
            return Some(stamp);
        }
        let stamp = NEXT_STAMP.fetch_add(1, Ordering::Relaxed);
        self.stamp_cell().set(Some(stamp));
        Some(stamp)
    }

    fn wrapped(&self) -> bool {
        match self {
            LiveRow::Ascii { wrapped, .. } | LiveRow::Wide { wrapped, .. } => *wrapped,
            LiveRow::Rich { row, .. } => row.wrapped,
        }
    }

    fn used(&self) -> usize {
        match self {
            LiveRow::Ascii { bytes, .. } => ascii_used(bytes),
            LiveRow::Wide { used, .. } => *used,
            LiveRow::Rich { row, dirty_end, .. } => used_to(row, *dirty_end),
        }
    }

    fn first_width(&self) -> u8 {
        match self {
            LiveRow::Ascii { .. } => 1,
            LiveRow::Wide { chars, .. } => match chars.first() {
                Some(ch) if !ch.is_ascii() => 2,
                _ => 1,
            },
            LiveRow::Rich { row, .. } => row.cells.first().map_or(1, |cell| cell.width),
        }
    }

    fn row(&self, cols: usize) -> &Row {
        match self {
            LiveRow::Rich { row, .. } => row,
            LiveRow::Ascii {
                bytes,
                runs,
                wrapped,
                expanded,
                ..
            } => expanded.get_or_init(|| expand_ascii(bytes, runs.as_deref(), *wrapped, cols)),
            LiveRow::Wide {
                chars,
                wrapped,
                expanded,
                ..
            } => expanded.get_or_init(|| expand_compact(chars, *wrapped, cols)),
        }
    }

    fn row_mut(&mut self, cols: usize) -> &mut Row {
        self.row_mut_to(cols, cols)
    }

    fn row_mut_to(&mut self, cols: usize, end: usize) -> &mut Row {
        let end = end.min(cols);
        if matches!(self, LiveRow::Ascii { .. } | LiveRow::Wide { .. }) {
            let old = std::mem::replace(self, LiveRow::blank());
            let (row, dirty_end) = match old {
                LiveRow::Ascii {
                    bytes,
                    runs,
                    wrapped,
                    expanded,
                    ..
                } => {
                    let dirty_end = bytes.len().min(cols).max(end);
                    let row = expanded
                        .into_inner()
                        .unwrap_or_else(|| expand_ascii(&bytes, runs.as_deref(), wrapped, cols));
                    (row, dirty_end)
                }
                LiveRow::Wide {
                    chars,
                    used,
                    wrapped,
                    expanded,
                    ..
                } => {
                    let dirty_end = used.min(cols).max(end);
                    let row = expanded
                        .into_inner()
                        .unwrap_or_else(|| expand_compact(&chars, wrapped, cols));
                    (row, dirty_end)
                }
                LiveRow::Rich { .. } => unreachable!(),
            };
            *self = LiveRow::Rich {
                row,
                dirty_end,
                stamp: StampCell::new(None),
            };
        }
        match self {
            LiveRow::Rich {
                row,
                dirty_end,
                stamp,
            } => {
                *dirty_end = (*dirty_end).max(end).min(cols);
                stamp.set(None);
                row
            }
            _ => unreachable!(),
        }
    }

    fn fit(&mut self, cols: usize) {
        match self {
            LiveRow::Ascii {
                bytes,
                runs,
                expanded,
                stamp,
                ..
            } => {
                clip_ascii(bytes, runs, cols);
                if let Some(row) = expanded.get_mut() {
                    fit_row(row, cols);
                }
                stamp.set(None);
            }
            LiveRow::Wide {
                chars,
                used,
                expanded,
                stamp,
                ..
            } => {
                clip_compact(chars, used, cols);
                if let Some(row) = expanded.get_mut() {
                    fit_row(row, cols);
                }
                stamp.set(None);
            }
            LiveRow::Rich {
                row,
                dirty_end,
                stamp,
            } => {
                fit_row(row, cols);
                *dirty_end = cols;
                stamp.set(None);
            }
        }
    }

    fn set_wrapped(&mut self, wrapped: bool) {
        match self {
            LiveRow::Ascii {
                wrapped: w,
                expanded,
                stamp,
                ..
            }
            | LiveRow::Wide {
                wrapped: w,
                expanded,
                stamp,
                ..
            } => {
                *w = wrapped;
                if let Some(row) = expanded.get_mut() {
                    row.wrapped = wrapped;
                }
                stamp.set(None);
            }
            LiveRow::Rich { row, stamp, .. } => {
                row.wrapped = wrapped;
                stamp.set(None);
            }
        }
    }

    fn reset_blank(&mut self, cols: usize, style: Style) {
        if style == Style::default() {
            if matches!(
                self,
                LiveRow::Wide { chars, used, .. } if !chars.is_empty() && *used == chars.len()
            ) {
                *self = LiveRow::blank();
                return;
            }
            match self {
                LiveRow::Ascii {
                    bytes,
                    runs,
                    wrapped,
                    expanded,
                    stamp,
                } => {
                    bytes.clear();
                    if let Some(runs) = runs.as_mut() {
                        runs.clear();
                    }
                    *wrapped = false;
                    expanded.take();
                    stamp.set(None);
                }
                LiveRow::Wide {
                    chars,
                    used,
                    wrapped,
                    expanded,
                    stamp,
                } => {
                    chars.clear();
                    *used = 0;
                    *wrapped = false;
                    expanded.take();
                    stamp.set(None);
                }
                LiveRow::Rich {
                    row,
                    dirty_end,
                    stamp,
                } => {
                    if row.cells.len() == cols {
                        let end = (*dirty_end).min(cols);
                        row.cells[..end].fill(Cell::default());
                    } else {
                        row.cells.clear();
                        row.cells.resize_with(cols, Cell::default);
                    }
                    *dirty_end = 0;
                    row.wrapped = false;
                    stamp.set(None);
                }
            }
            return;
        }
        if let LiveRow::Rich {
            row,
            dirty_end,
            stamp,
        } = self
        {
            let template = blank_cell(style);
            if row.cells.len() == cols {
                row.cells.fill(template);
            } else {
                row.cells.clear();
                row.cells.resize(cols, template);
            }
            *dirty_end = cols;
            row.wrapped = false;
            stamp.set(None);
            return;
        }
        let mut row = match self {
            LiveRow::Ascii { expanded, .. } | LiveRow::Wide { expanded, .. } => {
                expanded.take().unwrap_or_default()
            }
            LiveRow::Rich { .. } => unreachable!(),
        };
        row.cells.clear();
        row.cells.resize_with(cols, || blank_cell(style));
        row.wrapped = false;
        *self = LiveRow::Rich {
            row,
            dirty_end: cols,
            stamp: StampCell::new(None),
        };
    }

    /// Defer default-style compact ASCII/wide glyphs by appending to an
    /// existing compact row or converting an Ascii tail / long blank wide batch.
    fn try_write_wide_default(&mut self, cols: usize, x: usize, chars: &[char]) -> bool {
        debug_assert!(!chars.is_empty());
        debug_assert!(x + chars.len() * 2 <= cols);
        if let LiveRow::Wide {
            chars: dst,
            used,
            expanded,
            stamp,
            ..
        } = self
        {
            if x != *used {
                return false;
            }
            dst.extend_from_slice(chars);
            *used += chars.len() * 2;
            expanded.take();
            stamp.set(None);
            return true;
        }
        if let LiveRow::Ascii {
            bytes,
            runs,
            wrapped,
            ..
        } = self
        {
            if has_style_runs(runs) || x != bytes.len() || bytes.contains(&HOLE) {
                return false;
            }
            // A fresh ASCII row may start compact with two wide glyphs so a
            // following mixed ASCII tail stays deferred; Rich keeps its threshold.
            if bytes.is_empty() && chars.len() < WIDE_DEFER_MIN_ASCII {
                return false;
            }
            let wrapped = *wrapped;
            let used = bytes.len() + chars.len() * 2;
            let mut compact = Vec::with_capacity(bytes.len() + chars.len());
            compact.extend(bytes.iter().map(|&byte| byte as char));
            compact.extend_from_slice(chars);
            *self = LiveRow::Wide {
                chars: compact,
                used,
                wrapped,
                expanded: OnceCell::new(),
                stamp: StampCell::new(None),
            };
            return true;
        }
        if let LiveRow::Rich { row, dirty_end, .. } = self {
            if chars.len() < WIDE_DEFER_MIN || x != 0 {
                return false;
            }
            let blank = *dirty_end == 0
                || row.cells[..(*dirty_end).min(row.cells.len())]
                    .iter()
                    .all(is_blank);
            if !blank {
                return false;
            }
            let wrapped = row.wrapped;
            *self = LiveRow::Wide {
                chars: chars.to_vec(),
                used: chars.len() * 2,
                wrapped,
                expanded: OnceCell::new(),
                stamp: StampCell::new(None),
            };
            return true;
        }
        false
    }
}

/// Number of visible rows from the top through the last non-empty row,
/// never fewer than `minimum` (clamped to the visible height).
fn content_rows(visible: &VecDeque<LiveRow>, minimum: usize) -> usize {
    let mut end = visible.len();
    while end > minimum && !visible[end - 1].wrapped() && visible[end - 1].used() == 0 {
        end -= 1;
    }
    end
}

/// Compact scrollback entry: plain ASCII rows store bytes only, compact rows
/// store default-style ASCII/wide chars, and rich rows store only the used
/// prefix of cells.
enum Saved {
    Ascii {
        bytes: Vec<u8>,
        runs: Option<Box<StyleRuns>>,
        wrapped: bool,
    },
    Wide {
        chars: Vec<char>,
        used: usize,
        wrapped: bool,
    },
    Rich {
        cells: Vec<Cell>,
        wrapped: bool,
    },
}

fn clip_rich_cells(cells: &mut Vec<Cell>, cols: usize) {
    if cols < cells.len() {
        let mut count = cols;
        if count > 0 && cells[count - 1].width == 2 {
            count -= 1;
        }
        cells.truncate(count);
    }
}

impl Saved {
    fn matches_live(&self, live: &LiveRow) -> bool {
        matches!(
            (self, live),
            (Saved::Ascii { .. }, LiveRow::Ascii { .. })
                | (Saved::Wide { .. }, LiveRow::Wide { .. })
                | (Saved::Rich { .. }, LiveRow::Rich { .. })
        )
    }

    fn capacity_bytes(&self) -> usize {
        match self {
            Saved::Ascii { bytes, runs, .. } => bytes
                .capacity()
                .saturating_add(runs.as_ref().map_or(0, |runs| runs.capacity_bytes())),
            Saved::Wide { chars, .. } => {
                chars.capacity().saturating_mul(std::mem::size_of::<char>())
            }
            Saved::Rich { cells, .. } => {
                cells.capacity().saturating_mul(std::mem::size_of::<Cell>())
            }
        }
    }

    fn from_live(live: &mut LiveRow, cols: usize) -> Self {
        let mut saved = Saved::Ascii {
            bytes: Vec::new(),
            runs: None,
            wrapped: false,
        };
        saved.store_live(live, cols);
        saved
    }

    /// Store `live` into this history slot, reusing compact buffers while
    /// leaving the live row's full-width buffer available for reuse.
    ///
    /// The caller must reset or drop `live` afterwards; this leaves the row's
    /// stamp and reusable buffers for that reset step.
    fn store_live(&mut self, live: &mut LiveRow, cols: usize) {
        match live {
            LiveRow::Ascii {
                bytes,
                runs,
                wrapped,
                ..
            } => {
                clip_ascii(bytes, runs, cols);
                let styled = has_style_runs(runs);
                if let Saved::Ascii {
                    bytes: dst,
                    runs: dst_runs,
                    wrapped: dst_wrapped,
                } = self
                {
                    std::mem::swap(dst, bytes);
                    std::mem::swap(dst_runs, runs);
                    if !styled && dst_runs.as_deref().is_some_and(StyleRuns::is_empty) {
                        *dst_runs = None;
                    }
                    *dst_wrapped = *wrapped;
                } else if styled {
                    *self = Saved::Ascii {
                        bytes: std::mem::take(bytes),
                        runs: std::mem::take(runs),
                        wrapped: *wrapped,
                    };
                } else {
                    *self = Saved::Ascii {
                        bytes: std::mem::take(bytes),
                        runs: None,
                        wrapped: *wrapped,
                    };
                }
            }
            LiveRow::Wide {
                chars,
                used,
                wrapped,
                ..
            } => {
                clip_compact(chars, used, cols);
                if !chars.is_empty() && *used == chars.len() {
                    if let Saved::Ascii {
                        bytes: dst,
                        runs: dst_runs,
                        wrapped: dst_wrapped,
                    } = self
                    {
                        dst.clear();
                        dst.extend(chars.iter().map(|&ch| ch as u8));
                        *dst_runs = None;
                        *dst_wrapped = *wrapped;
                    } else {
                        *self = Saved::Ascii {
                            bytes: chars.iter().map(|&ch| ch as u8).collect(),
                            runs: None,
                            wrapped: *wrapped,
                        };
                    }
                    return;
                }
                if let Saved::Wide {
                    chars: dst,
                    used: dst_used,
                    wrapped: dst_wrapped,
                } = self
                {
                    std::mem::swap(dst, chars);
                    *dst_used = *used;
                    *used = 0;
                    *dst_wrapped = *wrapped;
                    chars.clear();
                } else {
                    *self = Saved::Wide {
                        chars: std::mem::take(chars),
                        used: *used,
                        wrapped: *wrapped,
                    };
                    *used = 0;
                }
            }
            LiveRow::Rich { row, dirty_end, .. } => {
                clip_rich_cells(&mut row.cells, cols);
                *dirty_end = (*dirty_end).min(row.cells.len());
                let width = used_to(row, *dirty_end);
                if let Saved::Rich {
                    cells: dst,
                    wrapped,
                } = self
                {
                    dst.clear();
                    dst.extend_from_slice(&row.cells[..width]);
                    *wrapped = row.wrapped;
                } else {
                    *self = Saved::Rich {
                        cells: row.cells[..width].to_vec(),
                        wrapped: row.wrapped,
                    };
                }
            }
        }
    }

    fn into_live(self, cols: usize) -> LiveRow {
        match self {
            Saved::Ascii {
                mut bytes,
                mut runs,
                wrapped,
            } => {
                clip_ascii(&mut bytes, &mut runs, cols);
                LiveRow::Ascii {
                    bytes,
                    runs,
                    wrapped,
                    expanded: OnceCell::new(),
                    stamp: StampCell::new(None),
                }
            }
            Saved::Wide {
                mut chars,
                mut used,
                wrapped,
            } => {
                clip_compact(&mut chars, &mut used, cols);
                LiveRow::Wide {
                    chars,
                    used,
                    wrapped,
                    expanded: OnceCell::new(),
                    stamp: StampCell::new(None),
                }
            }
            Saved::Rich { mut cells, wrapped } => {
                let mut count = cells.len().min(cols);
                if count > 0 && cells[count - 1].width == 2 {
                    count -= 1;
                }
                cells.truncate(count);
                cells.resize_with(cols, Cell::default);
                LiveRow::Rich {
                    row: Row { cells, wrapped },
                    dirty_end: cols,
                    stamp: StampCell::new(None),
                }
            }
        }
    }

    fn wrapped(&self) -> bool {
        match self {
            Saved::Ascii { wrapped, .. }
            | Saved::Wide { wrapped, .. }
            | Saved::Rich { wrapped, .. } => *wrapped,
        }
    }

    fn width(&self) -> usize {
        match self {
            Saved::Ascii { bytes, .. } => bytes.len(),
            Saved::Wide { used, .. } => *used,
            Saved::Rich { cells, .. } => cells.len(),
        }
    }

    fn first_width(&self) -> u8 {
        match self {
            Saved::Ascii { .. } => 1,
            Saved::Wide { chars, .. } => match chars.first() {
                Some(ch) if !ch.is_ascii() => 2,
                _ => 1,
            },
            Saved::Rich { cells, .. } => cells.first().map_or(1, |cell| cell.width),
        }
    }

    /// Width needed by the width-only resize fast path, or `None` when this
    /// row always requires reflow (wrapped or a rich row ending in a wide lead).
    fn fit_width(&self) -> Option<usize> {
        (!self.wrapped()
            && match self {
                Saved::Ascii { .. } | Saved::Wide { .. } => true,
                Saved::Rich { cells, .. } => !cells.last().is_some_and(|cell| cell.width == 2),
            })
        .then(|| self.width())
    }

    fn clip(&mut self, cols: usize) {
        match self {
            Saved::Ascii { bytes, runs, .. } => {
                clip_ascii(bytes, runs, cols);
            }
            Saved::Wide { chars, used, .. } => {
                clip_compact(chars, used, cols);
            }
            Saved::Rich { cells, .. } => {
                cells.truncate(cols);
                if cells.last().is_some_and(|cell| cell.width == 2) {
                    cells.pop();
                }
            }
        }
    }

    #[cfg(test)]
    fn decode(&self, cols: usize) -> Row {
        let mut row = Row::default();
        self.decode_into(&mut row, cols);
        row
    }

    fn decode_into(&self, dest: &mut Row, cols: usize) {
        dest.cells.clear();
        match self {
            Saved::Ascii {
                bytes,
                runs,
                wrapped,
            } => {
                push_ascii_text(&mut dest.cells, bytes, runs.as_deref(), cols);
                dest.wrapped = *wrapped;
            }
            Saved::Wide { chars, wrapped, .. } => {
                push_compact_cells(&mut dest.cells, chars, cols);
                dest.wrapped = *wrapped;
            }
            Saved::Rich { cells, wrapped } => {
                let mut count = cells.len().min(cols);
                if count > 0 && cells[count - 1].width == 2 {
                    count -= 1;
                }
                dest.cells.extend_from_slice(&cells[..count]);
                dest.wrapped = *wrapped;
            }
        }
        dest.cells.resize_with(cols, Cell::default);
    }
}

fn fit_row(row: &mut Row, cols: usize) {
    let len = row.cells.len();
    if cols < len {
        let mut count = cols;
        if count > 0 && row.cells[count - 1].width == 2 {
            count -= 1;
        }
        row.cells.truncate(count);
        row.cells.resize_with(cols, Cell::default);
    } else if cols > len {
        row.cells.resize_with(cols, Cell::default);
    }
}

fn write_ascii_rich(
    row: &mut Row,
    cols: usize,
    x: usize,
    bytes: &[u8],
    count: usize,
    style: Style,
) {
    let end = x + count;
    if x > 0 && row.cells[x].width == 0 {
        row.cells[x - 1] = blank_cell(style);
    }
    if end < cols && row.cells[end].width == 0 {
        row.cells[end] = blank_cell(style);
    }
    for (cell, &byte) in row.cells[x..end].iter_mut().zip(&bytes[..count]) {
        let ch = byte as char;
        cell.ch = ch;
        cell.extra.clear();
        cell.width = 1;
        cell.style = style;
        cell.explicit_space = ch == ' ';
    }
}

/// Blank the other half of a wide glyph split at `x`.
fn split_at(row: &mut Row, x: usize, style: Style) {
    if x < row.cells.len() && row.cells[x].width == 0 {
        if x > 0 {
            row.cells[x - 1] = blank_cell(style);
        }
        row.cells[x] = blank_cell(style);
    }
}

impl Grid {
    pub fn new(cols: usize, rows: usize, history_limit: usize) -> Self {
        assert!(cols > 0 && rows > 0, "grid dimensions must be nonzero");
        let mut visible = VecDeque::with_capacity(rows);
        for _ in 0..rows {
            visible.push_back(LiveRow::blank());
        }
        Self {
            cols,
            rows,
            view: 0,
            visible,
            history: VecDeque::new(),
            history_spare: None,
            history_fit_width: None,
            history_limit,
            cache: Vec::new(),
            blank: Row::new(cols),
        }
    }

    fn visible_row(&self, idx: usize) -> &Row {
        if let LiveRow::Ascii {
            bytes,
            wrapped: false,
            ..
        } = &self.visible[idx]
            && bytes.is_empty()
        {
            return &self.blank;
        }
        if let LiveRow::Wide {
            chars,
            wrapped: false,
            ..
        } = &self.visible[idx]
            && chars.is_empty()
        {
            return &self.blank;
        }
        self.visible[idx].row(self.cols)
    }

    /// Row relative to the viewport, including scrollback when scrolled up.
    pub fn row(&self, y: usize) -> &Row {
        assert!(y < self.rows, "row index out of bounds");
        if y < self.view {
            &self.cache[y]
        } else {
            self.visible_row(y - self.view)
        }
    }

    /// Lines scrolled up into history; zero shows the live screen.
    pub fn view(&self) -> usize {
        self.view
    }

    /// Number of retained scrollback lines.
    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    /// Absolute index where the viewport starts in all history and live rows.
    pub(crate) fn view_start(&self) -> usize {
        self.history.len() - self.view
    }

    /// Row relative to the live screen, ignoring scrollback.
    pub fn live(&self, y: usize) -> &Row {
        assert!(y < self.rows, "row index out of bounds");
        self.visible_row(y)
    }

    /// Row at an absolute index: oldest history is 0, live rows start at
    /// `history_len()`. Cached viewport history is borrowed directly;
    /// off-screen history is decoded into the reusable `scratch` row.
    pub(crate) fn absolute_row<'a>(&'a self, index: usize, scratch: &'a mut Row) -> &'a Row {
        if index >= self.history.len() {
            return self.live(index - self.history.len());
        }
        let start = self.view_start();
        if index >= start && index - start < self.cache.len() {
            return &self.cache[index - start];
        }
        self.history[index].decode_into(scratch, self.cols);
        scratch
    }

    /// Return the glyph immediately before `end_exclusive` on live row `y` as
    /// `(lead_column, ch, extra)`.
    ///
    /// Compact rows answer from deferred storage at the used-prefix tail without
    /// expanding; ASCII rows read their byte/hole/blank cell directly. Rich rows
    /// and interior positions fall back to the live row view.
    pub fn previous_glyph(&self, y: usize, end_exclusive: usize) -> Option<(usize, char, Extra)> {
        assert!(y < self.rows, "row index out of bounds");
        let end = end_exclusive.min(self.cols);
        if end == 0 {
            return None;
        }
        if let LiveRow::Wide { chars, used, .. } = &self.visible[y]
            && end == *used
        {
            let ch = *chars.last()?;
            let width = if ch.is_ascii() { 1 } else { 2 };
            return Some((end.saturating_sub(width), ch, Extra::default()));
        }
        if let LiveRow::Ascii { bytes, .. } = &self.visible[y] {
            let x = end - 1;
            let ch = match bytes.get(x) {
                Some(&HOLE) | None => ' ',
                Some(&byte) => byte as char,
            };
            return Some((x, ch, Extra::default()));
        }
        let row = self.live(y);
        let mut x = end - 1;
        if row.cells.get(x).is_some_and(|cell| cell.width == 0) {
            x = x.saturating_sub(1);
        }
        let cell = row.cells.get(x)?;
        Some((x, cell.ch, cell.extra))
    }

    #[cfg(test)]
    pub(crate) fn live_is_deferred(&self, y: usize) -> bool {
        assert!(y < self.rows, "row index out of bounds");
        match &self.visible[y] {
            LiveRow::Ascii { expanded, .. } | LiveRow::Wide { expanded, .. } => {
                expanded.get().is_none()
            }
            LiveRow::Rich { .. } => false,
        }
    }

    /// Mutable row relative to the live screen, ignoring scrollback.
    #[cfg(test)]
    pub fn live_mut(&mut self, y: usize) -> &mut Row {
        assert!(y < self.rows, "row index out of bounds");
        let cols = self.cols;
        self.visible[y].row_mut(cols)
    }

    /// Globally unique reusable stamp for a live row; history rows return
    /// `None` so callers fall back to comparing contents.
    pub fn row_stamp(&self, y: usize) -> Option<u64> {
        assert!(y < self.rows, "row index out of bounds");
        if y < self.view {
            None
        } else {
            self.visible[y - self.view].stamp()
        }
    }

    /// Mark a live row as soft-wrapped without expanding a deferred row.
    pub fn mark_wrapped(&mut self, y: usize) {
        assert!(y < self.rows, "row index out of bounds");
        self.visible[y].set_wrapped(true);
    }

    /// Clear soft-wrap state on a live row without expanding a deferred row.
    #[inline]
    pub(crate) fn clear_wrapped(&mut self, y: usize) -> bool {
        assert!(y < self.rows, "row index out of bounds");
        if self.visible[y].wrapped() {
            self.visible[y].set_wrapped(false);
            true
        } else {
            false
        }
    }

    /// Scroll the viewport; positive values scroll up into history.
    pub fn scroll_view(&mut self, delta: i32) {
        let target = self.view as i64 + delta as i64;
        let view = target.clamp(0, self.history.len() as i64) as usize;
        if view != self.view {
            self.view = view;
            self.refresh_cache();
        }
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
        self.history_spare = None;
        self.history_fit_width = None;
        self.cache.clear();
        self.view = 0;
    }

    /// Scroll `[top, bottom)` up for positive `delta`, down for negative.
    ///
    /// A full-screen upward scroll pushes the top rows into history, bounded
    /// by the history limit; rows scrolled out in any other case are discarded.
    /// Vacated rows are blanked with `style`.
    pub fn scroll(&mut self, top: usize, bottom: usize, delta: i32, style: Style) {
        assert!(
            top <= bottom && bottom <= self.rows,
            "scroll bounds out of range"
        );
        let count = (delta.unsigned_abs() as usize).min(bottom - top);
        if count == 0 {
            return;
        }
        if delta > 0 {
            if top == 0 && bottom == self.rows {
                self.scroll_full_up(count, style);
                return;
            }
            self.visible.make_contiguous()[top..bottom].rotate_left(count);
            for i in bottom - count..bottom {
                self.visible[i].reset_blank(self.cols, style);
            }
        } else if top == 0 && bottom == self.rows {
            for _ in 0..count {
                let mut row = self.visible.pop_back().expect("visible rows nonempty");
                row.reset_blank(self.cols, style);
                self.visible.push_front(row);
            }
        } else {
            self.visible.make_contiguous()[top..bottom].rotate_right(count);
            for i in top..top + count {
                self.visible[i].reset_blank(self.cols, style);
            }
        }
    }

    fn scroll_full_up(&mut self, count: usize, style: Style) {
        let cols = self.cols;
        let old_view = self.view;
        self.history_fit_width = None;
        for _ in 0..count {
            self.visible.rotate_left(1);
            let live = self.visible.back_mut().expect("visible rows nonempty");
            if self.history_limit > 0 {
                if self.history.len() == self.history_limit {
                    self.history.rotate_left(1);
                    let slot = self.history.back_mut().expect("history limit is nonzero");
                    if !slot.matches_live(live) {
                        let mut spare = self.history_spare.take().unwrap_or(Saved::Ascii {
                            bytes: Vec::new(),
                            runs: None,
                            wrapped: false,
                        });
                        std::mem::swap(slot, &mut spare);
                        self.history_spare =
                            (spare.capacity_bytes() <= HISTORY_SPARE_MAX_BYTES).then_some(spare);
                    }
                    slot.store_live(live, cols);
                } else {
                    self.history.push_back(Saved::from_live(live, cols));
                }
            }
            live.reset_blank(cols, style);
        }
        if old_view == 0 {
            return;
        }
        let new_len = self.history.len();
        let new_view = (old_view + count).min(new_len);
        self.view = new_view;
        if old_view + count <= new_len {
            // The anchored window keeps the same lines even when the oldest
            // history entry was evicted; only decode newly exposed rows.
            let new_count = new_view.min(self.rows);
            if new_count > self.cache.len() {
                let start = new_len - new_view;
                let have = self.cache.len();
                for i in have..new_count {
                    let saved = &self.history[start + i];
                    let mut row = Row::default();
                    saved.decode_into(&mut row, cols);
                    self.cache.push(row);
                }
            }
        } else {
            self.refresh_cache();
        }
    }

    fn refresh_cache(&mut self) {
        if self.view == 0 || self.history.is_empty() {
            self.cache.clear();
            return;
        }
        let cols = self.cols;
        let start = self.view_start();
        let count = self.view.min(self.rows);
        self.cache.truncate(count);
        for i in 0..count {
            let saved = &self.history[start + i];
            if i < self.cache.len() {
                saved.decode_into(&mut self.cache[i], cols);
            } else {
                let mut row = Row::default();
                saved.decode_into(&mut row, cols);
                self.cache.push(row);
            }
        }
    }

    /// Erase `[from, to)` on live row `y`, blanking cells with `style`.
    ///
    /// Halves of wide glyphs cut by the range are blanked too so no detached
    /// spacer or lead survives.
    pub fn erase(&mut self, y: usize, from: usize, to: usize, style: Style) {
        assert!(y < self.rows, "row index out of bounds");
        let cols = self.cols;
        let start = from.min(cols);
        let end = to.min(cols);
        if start >= end {
            return;
        }
        if start == 0 && end == cols {
            self.visible[y].reset_blank(cols, style);
            return;
        }
        if style == Style::default()
            && let LiveRow::Ascii {
                bytes,
                runs,
                expanded,
                stamp,
                ..
            } = &mut self.visible[y]
            && !has_style_runs(runs)
        {
            stamp.set(None);
            let clear_end = end.min(bytes.len());
            if start < clear_end {
                bytes[start..clear_end].fill(HOLE);
                trim_ascii_holes(bytes);
                if let Some(row) = expanded.get_mut() {
                    row.cells[start..clear_end].fill(Cell::default());
                }
            }
            return;
        }
        let row = self.visible[y].row_mut(cols);
        let mut left = start;
        if start > 0 && row.cells[start].width == 0 {
            left = start - 1;
            row.cells[left] = blank_cell(style);
        }
        let mut right = end;
        if end < cols && row.cells[end].width == 0 {
            row.cells[end] = blank_cell(style);
            right += 1;
        }
        for cell in &mut row.cells[start..end] {
            *cell = blank_cell(style);
        }
        if left == 0 && right == cols {
            row.wrapped = false;
        }
    }

    /// Insert `count` blank cells at `x` on live row `y`, shifting right and
    /// dropping overflow past the right edge.
    pub fn insert(&mut self, y: usize, x: usize, count: usize, style: Style) {
        self.shift(y, x, count, style, true);
    }

    /// Delete `count` cells at `x` on live row `y`, shifting left and blanking
    /// the vacated cells at the right edge with `style`.
    pub fn delete(&mut self, y: usize, x: usize, count: usize, style: Style) {
        self.shift(y, x, count, style, false);
    }

    fn shift(&mut self, y: usize, x: usize, count: usize, style: Style, right: bool) {
        assert!(y < self.rows, "row index out of bounds");
        if x >= self.cols || count == 0 {
            return;
        }
        let cols = self.cols;
        let count = count.min(cols - x);
        let row = self.visible[y].row_mut(cols);
        if right {
            let stop = cols - count;
            split_at(row, x, style);
            split_at(row, stop, style);
            row.cells[x..cols].rotate_right(count);
            for cell in &mut row.cells[x..x + count] {
                *cell = blank_cell(style);
            }
        } else {
            let src = x + count;
            split_at(row, x, style);
            split_at(row, src, style);
            row.cells[x..cols].rotate_left(count);
            let stop = cols - count;
            for cell in &mut row.cells[stop..cols] {
                *cell = blank_cell(style);
            }
        }
        if count == cols {
            row.wrapped = false;
        }
    }

    /// Write a glyph of `width` (1 or 2) at live row `y`, column `x`.
    ///
    /// Out-of-bounds writes are ignored and a wide glyph that does not fit in
    /// the last column is narrowed to width 1. Overwriting either half of an
    /// existing wide glyph blanks the other half with `style`.
    pub fn put(&mut self, y: usize, x: usize, ch: char, width: u8, style: Style) {
        assert!(y < self.rows, "row index out of bounds");
        if x >= self.cols {
            return;
        }
        assert!(width == 1 || width == 2, "glyph width must be 1 or 2");
        let cols = self.cols;
        let width = if width == 2 && x + 2 > cols { 1 } else { width };
        if width == 2
            && style == Style::default()
            && !ch.is_ascii()
            && self.visible[y].try_write_wide_default(cols, x, &[ch])
        {
            return;
        }
        if width == 1
            && style == Style::default()
            && ch.is_ascii()
            && let LiveRow::Wide {
                chars,
                used,
                expanded,
                stamp,
                ..
            } = &mut self.visible[y]
            && x == *used
            && (!chars.is_empty() || chars.capacity() > 0)
        {
            chars.push(ch);
            *used += 1;
            expanded.take();
            stamp.set(None);
            return;
        }
        if width == 1
            && style == Style::default()
            && ch.is_ascii()
            && let LiveRow::Ascii {
                bytes,
                runs,
                expanded,
                stamp,
                ..
            } = &mut self.visible[y]
            && !has_style_runs(runs)
        {
            if x >= bytes.len() {
                if x > bytes.len() {
                    bytes.resize(x, HOLE);
                }
                bytes.push(ch as u8);
            } else {
                bytes[x] = ch as u8;
            }
            if let Some(row) = expanded.get_mut() {
                let cell = &mut row.cells[x];
                cell.ch = ch;
                cell.extra.clear();
                cell.width = 1;
                cell.style = Style::default();
                cell.explicit_space = ch == ' ';
            }
            stamp.set(None);
            return;
        }
        let end = x + width as usize;
        let row = self.visible[y].row_mut_to(cols, end);
        if row.cells[x].width == 0 && x > 0 {
            row.cells[x - 1] = blank_cell(style);
        }
        if width == 1 {
            if row.cells[x].width == 2 && x + 1 < cols {
                row.cells[x + 1] = blank_cell(style);
            }
            row.cells[x] = Cell {
                ch,
                extra: Default::default(),
                width: 1,
                style,
                explicit_space: ch == ' ',
            };
        } else {
            if row.cells[x + 1].width == 2 && x + 2 < cols {
                row.cells[x + 2] = blank_cell(style);
            }
            row.cells[x] = Cell {
                ch,
                extra: Default::default(),
                width: 2,
                style,
                explicit_space: ch == ' ',
            };
            row.cells[x + 1] = Cell {
                width: 0,
                style,
                ..Cell::default()
            };
        }
    }

    /// Append a combining scalar to the cell at `(x, y)`.
    ///
    /// Only the cell column extends the dirty bound, so existing later content
    /// and wide glyphs stay intact and the row stamp is invalidated.
    pub fn append_extra(&mut self, y: usize, x: usize, ch: char) {
        assert!(y < self.rows, "row index out of bounds");
        if x >= self.cols {
            return;
        }
        let cols = self.cols;
        let row = self.visible[y].row_mut_to(cols, x + 1);
        row.cells[x].extra.push(ch);
    }

    /// Write a run of ASCII bytes on live row `y` starting at column `x`.
    ///
    /// The caller guarantees the run stays within one row; bytes past the
    /// right edge are ignored. Spaces are marked explicit, and wide glyph
    /// halves cut at either edge are blanked with `style`.
    pub fn write_ascii(&mut self, y: usize, x: usize, bytes: &[u8], style: Style) {
        assert!(y < self.rows, "row index out of bounds");
        if x >= self.cols || bytes.is_empty() {
            return;
        }
        let cols = self.cols;
        let count = bytes.len().min(cols - x);
        debug_assert!(bytes[..count].is_ascii(), "write_ascii expects ASCII");
        if style == Style::default() {
            let input = &bytes[..count];
            if let LiveRow::Ascii {
                bytes: dst,
                runs,
                expanded,
                stamp,
                ..
            } = &mut self.visible[y]
            {
                let styled = has_style_runs(runs);
                if !styled || dst.is_empty() || (x == 0 && count == cols) {
                    if styled && let Some(runs) = runs.as_deref_mut() {
                        runs.clear();
                    }
                    let end = x + count;
                    if dst.len() < end {
                        if dst.len() < x {
                            dst.resize(x, HOLE);
                        }
                        let overlap = dst.len() - x;
                        if overlap > 0 {
                            dst[x..].copy_from_slice(&input[..overlap]);
                        }
                        dst.extend_from_slice(&input[overlap..]);
                    } else {
                        dst[x..end].copy_from_slice(input);
                    }
                    if let Some(row) = expanded.get_mut() {
                        for (i, &byte) in input.iter().enumerate() {
                            let ch = byte as char;
                            let cell = &mut row.cells[x + i];
                            cell.ch = ch;
                            cell.extra.clear();
                            cell.width = 1;
                            cell.style = Style::default();
                            cell.explicit_space = ch == ' ';
                        }
                    }
                    stamp.set(None);
                    return;
                }
                if x == dst.len() {
                    append_styled_ascii(dst, runs, expanded, stamp, input, Style::default());
                    return;
                }
            }
            if let LiveRow::Wide {
                chars,
                used,
                expanded,
                stamp,
                ..
            } = &mut self.visible[y]
                && x == *used
                && (!chars.is_empty() || (chars.capacity() > 0 && x + count < cols))
            {
                chars.extend(input.iter().map(|&byte| byte as char));
                *used += count;
                expanded.take();
                stamp.set(None);
                return;
            }
            let convert = match &self.visible[y] {
                LiveRow::Rich { row, dirty_end, .. } => {
                    x == 0
                        && (count == cols
                            || *dirty_end == 0
                            || row.cells[..(*dirty_end).min(row.cells.len())]
                                .iter()
                                .all(is_blank))
                }
                LiveRow::Wide { chars, .. } => x == 0 && (count == cols || chars.is_empty()),
                LiveRow::Ascii { .. } => false,
            };
            if convert {
                let old = std::mem::replace(&mut self.visible[y], LiveRow::blank());
                match old {
                    LiveRow::Rich { mut row, .. } => {
                        for (i, &byte) in input.iter().enumerate() {
                            let ch = byte as char;
                            let cell = &mut row.cells[i];
                            cell.ch = ch;
                            cell.extra.clear();
                            cell.width = 1;
                            cell.style = Style::default();
                            cell.explicit_space = ch == ' ';
                        }
                        let wrapped = row.wrapped;
                        self.visible[y] = LiveRow::Ascii {
                            bytes: input.to_vec(),
                            runs: None,
                            wrapped,
                            expanded: OnceCell::from(row),
                            stamp: StampCell::new(None),
                        };
                    }
                    LiveRow::Wide { wrapped, .. } => {
                        self.visible[y] = LiveRow::Ascii {
                            bytes: input.to_vec(),
                            runs: None,
                            wrapped,
                            expanded: OnceCell::new(),
                            stamp: StampCell::new(None),
                        };
                    }
                    _ => unreachable!(),
                }
                return;
            }
        } else if let LiveRow::Ascii {
            bytes: dst,
            runs,
            expanded,
            stamp,
            ..
        } = &mut self.visible[y]
        {
            let input = &bytes[..count];
            let full_overwrite = x == 0 && count == cols;
            let can_append = (dst.is_empty() && x == 0)
                || (x == dst.len() && (has_style_runs(runs) || !dst.contains(&HOLE)));
            if full_overwrite || can_append {
                if full_overwrite {
                    dst.clear();
                }
                append_styled_ascii(dst, runs, expanded, stamp, input, style);
                return;
            }
        }
        let row = self.visible[y].row_mut_to(cols, x + count);
        write_ascii_rich(row, cols, x, bytes, count, style);
    }

    /// Write a run of two-column glyphs on live row `y` starting at column `x`.
    ///
    /// The caller guarantees the run fits in the row; overflowing glyphs are
    /// ignored. Wide glyph halves cut at either edge are blanked with `style`.
    pub fn write_wide(&mut self, y: usize, x: usize, chars: &[char], style: Style) {
        assert!(y < self.rows, "row index out of bounds");
        if x >= self.cols || chars.is_empty() {
            return;
        }
        let cols = self.cols;
        let count = chars.len().min((cols - x) / 2);
        debug_assert_eq!(count, chars.len(), "write_wide must fit within one row");
        debug_assert!(
            chars.iter().all(|ch| !ch.is_ascii()),
            "write_wide expects non-ASCII glyphs"
        );
        if count == 0 {
            return;
        }
        let end = x + count * 2;
        if style == Style::default()
            && self.visible[y].try_write_wide_default(cols, x, &chars[..count])
        {
            return;
        }
        let row = self.visible[y].row_mut_to(cols, end);
        if x > 0 && row.cells[x].width == 0 {
            row.cells[x - 1] = blank_cell(style);
        }
        if end < cols && row.cells[end].width == 0 {
            row.cells[end] = blank_cell(style);
        }
        for (i, &ch) in chars[..count].iter().enumerate() {
            let col = x + i * 2;
            {
                let lead = &mut row.cells[col];
                lead.ch = ch;
                lead.extra.clear();
                lead.width = 2;
                lead.style = style;
                lead.explicit_space = ch == ' ';
            }
            {
                let spacer = &mut row.cells[col + 1];
                spacer.ch = ' ';
                spacer.extra.clear();
                spacer.width = 0;
                spacer.style = style;
                spacer.explicit_space = false;
            }
        }
    }

    /// Advance past the mapped last cell, including a wide glyph restored
    /// from a one-column grid. A spacer already marks the glyph's last cell.
    pub(crate) fn after_resize_glyph(&self, x: usize, y: usize) -> (usize, bool) {
        let next = x + usize::from(self.live(y).cells[x].width.max(1));
        (next.min(self.cols - 1), next >= self.cols)
    }

    /// Resize the grid, returning the clamped cursor position `(x, y)`.
    ///
    /// On the main screen a width change reflows logical lines according to
    /// their `wrapped` flags, preserving history, cursor position and wide
    /// glyphs. Lines that all fit without wrapping take a fast path that keeps
    /// history compressed. Height changes move rows between history and
    /// viewport. An alternate screen (`history_limit == 0`) only clips or pads.
    pub fn resize(&mut self, cols: usize, rows: usize, cursor: (usize, usize)) -> (usize, usize) {
        assert!(cols > 0 && rows > 0, "grid dimensions must be nonzero");
        let old_cols = self.cols;
        let old_rows = self.rows;
        let cx = cursor.0.min(old_cols - 1);
        let cy = cursor.1.min(old_rows - 1);
        if cols == old_cols && rows == old_rows {
            return (cx, cy);
        }
        if self.history_limit == 0 {
            if rows == old_rows {
                self.fit_visible(cols);
                return (cx.min(cols - 1), cy);
            }
            return self.resize_rows(cols, rows, cx, cy).0;
        }
        if cols != old_cols {
            if cx < cols && self.fits(cols) {
                if rows == old_rows {
                    self.fit_visible(cols);
                    return (cx, cy);
                }
                return self.resize_rows(cols, rows, cx, cy).0;
            }
            return self.resize_reflow(cols, rows, cx, cy);
        }
        self.resize_rows(cols, rows, cx, cy).0
    }

    /// Resize without reflowing logical lines, for absolute image placements.
    ///
    /// History lines are retained and clipped to the new width; height changes
    /// still move rows between history and viewport. Returns the clamped cursor
    /// and a vertical shift: positive means content scrolled up (rows pushed
    /// into history), negative means history rows were pulled into the
    /// viewport, and an alternate screen (`history_limit == 0`) reports zero.
    pub fn resize_fixed(
        &mut self,
        cols: usize,
        rows: usize,
        cursor: (usize, usize),
    ) -> ((usize, usize), i32) {
        assert!(cols > 0 && rows > 0, "grid dimensions must be nonzero");
        let old_cols = self.cols;
        let old_rows = self.rows;
        let cx = cursor.0.min(old_cols - 1);
        let cy = cursor.1.min(old_rows - 1);
        if cols == old_cols && rows == old_rows {
            return ((cx, cy), 0);
        }
        if cols != old_cols && rows == old_rows && self.fits(cols) {
            self.fit_visible(cols);
            return ((cx.min(cols - 1), cy), 0);
        }
        self.resize_rows(cols, rows, cx, cy)
    }

    /// Whether every row fits `cols` without wrapping, so width changes need
    /// no reflow. One-column grids always reflow to restore narrowed glyphs.
    fn fits(&mut self, cols: usize) -> bool {
        if self.cols == 1 {
            return false;
        }
        if !self
            .visible
            .iter()
            .all(|row| !row.wrapped() && row.used() <= cols)
        {
            return false;
        }
        if let Some(width) = self.history_fit_width {
            return cols >= width;
        }
        let mut max_width = 0;
        for saved in &self.history {
            let Some(width) = saved.fit_width() else {
                return false;
            };
            if width > cols {
                return false;
            }
            max_width = max_width.max(width);
        }
        self.history_fit_width = Some(max_width);
        true
    }

    /// Fast width-only resize when every row already fits: resize visible
    /// rows in place and rebuild only the viewport cache.
    fn fit_visible(&mut self, cols: usize) {
        for row in &mut self.visible {
            row.fit(cols);
        }
        self.cols = cols;
        self.blank = Row::new(cols);
        self.refresh_cache();
    }

    /// Line-level resize: clip or pad rows to `cols`, move rows between history
    /// and viewport for the new height, and rebuild the viewport cache. Returns
    /// the clamped cursor and the real vertical shift of the screen origin.
    fn resize_rows(
        &mut self,
        cols: usize,
        rows: usize,
        cx: usize,
        cy: usize,
    ) -> ((usize, usize), i32) {
        let old_cols = self.cols;
        let old_rows = self.rows;
        self.history_fit_width = None;
        let history_len = self.history.len();
        let keep = if self.history_limit == 0 {
            old_rows.min(rows)
        } else {
            content_rows(&self.visible, rows.max(cy + 1))
        };
        let total = history_len + keep;
        let screen = total.saturating_sub(rows);
        let shift = screen as i64 - history_len as i64;
        let shift = if shift >= 0 {
            i32::try_from(shift).unwrap_or(i32::MAX)
        } else {
            i32::try_from(shift).unwrap_or(i32::MIN)
        };
        let drop = screen.saturating_sub(self.history_limit);
        let hist_start = drop.min(history_len);
        let hist_end = screen.min(history_len);
        for _ in 0..hist_start {
            self.history.pop_front();
        }
        let kept = hist_end - hist_start;
        let moved_history: Vec<Saved> = if hist_end < history_len {
            self.history.drain(kept..).collect()
        } else {
            Vec::new()
        };
        if cols != old_cols {
            for saved in &mut self.history {
                saved.clip(cols);
            }
        }
        let vis_hist_start = drop.saturating_sub(history_len);
        let vis_hist_end = screen.saturating_sub(history_len);
        let old_visible = std::mem::take(&mut self.visible);
        let mut visible_iter = old_visible.into_iter().skip(vis_hist_start);
        for _ in vis_hist_start..vis_hist_end {
            let mut live = visible_iter.next().expect("visible row in range");
            self.history.push_back(Saved::from_live(&mut live, cols));
        }
        let mut visible = VecDeque::with_capacity(rows);
        for saved in moved_history {
            visible.push_back(saved.into_live(cols));
        }
        for mut live in visible_iter.take(keep.saturating_sub(vis_hist_end)) {
            live.fit(cols);
            visible.push_back(live);
        }
        while visible.len() < rows {
            visible.push_back(LiveRow::blank());
        }
        let cy_abs = history_len + cy;
        let new_cy = cy_abs.saturating_sub(screen).min(rows - 1);
        self.visible = visible;
        self.cols = cols;
        self.rows = rows;
        self.blank = Row::new(cols);
        self.view = self.view.min(self.history.len());
        self.refresh_cache();
        ((cx.min(cols - 1), new_cy), shift)
    }

    /// A wide glyph may leave one implicit cell at a soft wrap. An explicit
    /// space still occupies a column and must survive both copying and reflow.
    pub(crate) fn wrapped_width(&self, y: usize, row: &Row) -> usize {
        if !row.wrapped || !row.cells.last().is_some_and(is_blank) {
            return self.cols;
        }
        let next = y + 1;
        let wide = if let Some(saved) = self.history.get(next) {
            saved.first_width() == 2
        } else {
            self.visible
                .get(next - self.history.len())
                .is_some_and(|row| row.first_width() == 2)
        };
        self.cols - usize::from(wide)
    }

    fn resize_reflow(&mut self, cols: usize, rows: usize, cx: usize, cy: usize) -> (usize, usize) {
        let old_cols = self.cols;
        let old_rows = self.rows;
        let history_len = self.history.len();
        let live_rows = content_rows(&self.visible, cy + 1);
        let end = history_len + live_rows;
        let cursor_abs = history_len + cy;
        let mut next = Grid::new(cols, rows, self.history_limit);
        let mut mapped_x = cx.min(cols - 1);
        let mut mapped_y = cy.min(rows - 1);
        let mut live_start = 0;
        let mut scratch = Row::default();

        let mut out = Reflow {
            grid: &mut next,
            line: 0,
            col: 0,
        };
        for i in 0..end {
            let src = if i < history_len {
                self.history[i].decode_into(&mut scratch, old_cols);
                &scratch
            } else {
                self.visible_row(i - history_len)
            };
            let mut width = if src.wrapped && i + 1 < end {
                self.wrapped_width(i, src)
            } else {
                used(src)
            };
            if i == cursor_abs {
                width = width.max(cx + 1);
            }
            if i == history_len {
                live_start = out.line;
            }
            let mut x = 0;
            while x < width {
                let chunk = out.copy(src, x, width);
                if i == history_len && x == 0 {
                    live_start = out.line;
                }
                if i == cursor_abs && (x..x + chunk.read).contains(&cx) {
                    mapped_y = out.line;
                    mapped_x = out.col - chunk.written + (cx - x).min(chunk.written - 1);
                }
                x += chunk.read;
            }
            if i + 1 == end {
                out.finish_line();
            } else if !src.wrapped {
                out.newline(false);
            }
        }
        let total = out.line + 1;

        let padding = (old_rows - live_rows).min(rows.saturating_sub(total - live_start));
        let screen = (total + padding).saturating_sub(rows);
        let base_screen = total.saturating_sub(rows);
        if screen > base_screen {
            let shift = i32::try_from(screen - base_screen).unwrap_or(i32::MAX);
            next.scroll(0, rows, shift, Style::default());
        }
        let new_cx = mapped_x.min(cols - 1);
        let new_cy = mapped_y.saturating_sub(screen).min(rows - 1);
        let view = self.view.min(next.history.len());
        *self = next;
        self.view = view;
        self.refresh_cache();
        (new_cx, new_cy)
    }
}

struct Chunk {
    read: usize,
    written: usize,
}

/// Streams logical lines into a fresh grid during width reflow.
struct Reflow<'a> {
    grid: &'a mut Grid,
    line: usize,
    col: usize,
}

impl Reflow<'_> {
    fn current(&mut self) -> &mut LiveRow {
        let idx = self.line.min(self.grid.rows - 1);
        &mut self.grid.visible[idx]
    }

    fn newline(&mut self, wrapped: bool) {
        self.current().set_wrapped(wrapped);
        self.col = 0;
        self.line += 1;
        if self.line >= self.grid.rows {
            self.grid.scroll(0, self.grid.rows, 1, Style::default());
        }
    }

    fn finish_line(&mut self) {
        self.current().set_wrapped(false);
    }

    fn copy(&mut self, row: &Row, x: usize, end: usize) -> Chunk {
        let cols = self.grid.cols;
        if self.col == cols {
            self.newline(true);
        }
        let src = &row.cells[x..end];
        let first = &src[0];
        // A wide glyph narrowed by a one-column reflow keeps its character but
        // loses its width; restore it when the grid widens again.
        let restore_wide =
            cols > 1 && row.cells.len() == 1 && first.width == 1 && first.ch.width() == Some(2);
        let wide = first.width == 2 || restore_wide;
        if wide && cols > 1 && self.col + 1 == cols {
            self.newline(true);
        }
        let col = self.col;
        let idx = self.line.min(self.grid.rows - 1);
        let chunk = {
            let dest = self.grid.visible[idx].row_mut(cols);
            if first.width == 0 {
                // Orphan spacer: render a styled blank instead of a detached half.
                dest.cells[col] = blank_cell(first.style);
                Chunk {
                    read: 1,
                    written: 1,
                }
            } else if cols == 1 && wide {
                let mut cell = *first;
                cell.width = 1;
                dest.cells[0] = cell;
                Chunk {
                    read: src.len().min(2),
                    written: 1,
                }
            } else if restore_wide {
                dest.cells[col] = *first;
                dest.cells[col].width = 2;
                dest.cells[col + 1] = Cell {
                    width: 0,
                    style: first.style,
                    ..Cell::default()
                };
                Chunk {
                    read: 1,
                    written: 2,
                }
            } else {
                let avail = cols - col;
                let mut count = src.len().min(avail);
                if count > 0 && src[count - 1].width == 2 {
                    count -= 1;
                }
                if count == 0 {
                    if wide && avail >= 2 {
                        dest.cells[col] = *first;
                        dest.cells[col + 1] = Cell {
                            width: 0,
                            style: first.style,
                            ..Cell::default()
                        };
                        Chunk {
                            read: 1,
                            written: 2,
                        }
                    } else {
                        let mut cell = *first;
                        cell.width = 1;
                        dest.cells[col] = cell;
                        Chunk {
                            read: 1,
                            written: 1,
                        }
                    }
                } else {
                    dest.cells[col..col + count].copy_from_slice(&src[..count]);
                    Chunk {
                        read: count,
                        written: count,
                    }
                }
            }
        };
        self.col += chunk.written;
        chunk
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Color, StyleFlags};

    fn colored() -> Style {
        Style {
            bg: Color::Rgb(0x34, 0x78, 0x10),
            flags: StyleFlags::UNDERLINE,
            ..Style::default()
        }
    }

    fn put_text(g: &mut Grid, y: usize, text: &str) {
        for (x, ch) in text.chars().enumerate() {
            g.put(y, x, ch, 1, Style::default());
        }
    }

    fn expect_text(row: &Row, text: &str) {
        assert_eq!(row.cells.len(), text.chars().count());
        for (cell, ch) in row.cells.iter().zip(text.chars()) {
            assert_eq!(cell.ch, ch);
            assert_eq!(cell.width, 1);
            assert!(cell.extra.is_empty());
        }
    }

    fn expect_prefix(row: &Row, text: &str) {
        assert!(row.cells.len() >= text.chars().count());
        for (cell, ch) in row.cells.iter().zip(text.chars()) {
            assert_eq!(cell.ch, ch);
            assert_eq!(cell.width, 1);
        }
    }

    fn history_row(g: &Grid, index: usize) -> Row {
        g.history[index].decode(g.cols)
    }

    #[test]
    fn history_is_bounded_and_view_navigates_it() {
        let mut g = Grid::new(3, 2, 2);
        put_text(&mut g, 0, "A0 ");
        g.live_mut(0).wrapped = true;
        g.scroll(0, 2, 1, Style::default());
        put_text(&mut g, 0, "A1 ");
        g.live_mut(0).wrapped = true;
        g.scroll(0, 2, 1, Style::default());
        put_text(&mut g, 0, "A2 ");
        g.scroll(0, 2, 1, Style::default());

        assert_eq!(g.history.len(), 2);
        g.scroll_view(1);
        assert_eq!(g.view(), 1);
        expect_text(g.row(0), "A2 ");
        expect_text(g.row(1), "   ");
        g.scroll_view(1);
        assert_eq!(g.view(), 2);
        expect_text(g.row(0), "A1 ");
        assert!(g.row(0).wrapped);
        expect_text(g.row(1), "A2 ");
        g.scroll_view(50);
        assert_eq!(g.view(), 2);
        g.scroll_view(-50);
        assert_eq!(g.view(), 0);

        // Live rows stay addressable while the viewport is scrolled.
        expect_text(g.live(0), "   ");
        g.live_mut(0).cells[0].ch = 'X';
        expect_text(g.live(0), "X  ");
        g.scroll_view(2);
        expect_text(g.row(1), "A2 ");
        g.scroll_view(-1);
        expect_text(g.row(1), "X  ");

        g.clear_history();
        assert_eq!(g.view(), 0);
        assert_eq!(g.history.len(), 0);
        g.scroll_view(1);
        assert_eq!(g.view(), 0);
    }

    #[test]
    fn absolute_row_covers_cache_offscreen_live_and_wide_rows() {
        let mut g = Grid::new(8, 2, 8);
        g.write_ascii(0, 0, b"0000", Style::default());
        g.mark_wrapped(0);
        g.scroll(0, 2, 1, Style::default());
        g.write_ascii(0, 0, b"1111", Style::default());
        g.scroll(0, 2, 1, Style::default());
        g.write_ascii(0, 0, b"AB", Style::default());
        g.put(0, 2, '中', 2, Style::default());
        g.mark_wrapped(0);
        g.scroll(0, 2, 1, Style::default());
        g.write_ascii(0, 0, b"3333", Style::default());
        g.scroll(0, 2, 1, Style::default());
        g.write_ascii(0, 0, b"LIVE", Style::default());
        g.write_ascii(1, 0, b"TAIL", Style::default());
        g.scroll_view(3);
        let (view, cache_ptr) = (g.view(), g.cache.as_ptr());
        let live0 = g.live(0) as *const Row;
        let mut scratch = Row::default();
        for (i, text, wrapped, cached) in [
            (0, "0000", true, false),
            (1, "1111", false, true),
            (2, "AB", true, true),
            (3, "3333", false, false),
            (4, "LIVE", false, false),
            (5, "TAIL", false, false),
        ] {
            let row = g.absolute_row(i, &mut scratch);
            expect_prefix(row, text);
            assert_eq!(row.wrapped, wrapped, "row {i}");
            if cached {
                assert!(std::ptr::eq(row, &g.cache[i - 1]));
            }
            if i == 2 {
                assert_eq!((row.cells[2].ch, row.cells[2].width), ('中', 2));
                assert_eq!(row.cells[3].width, 0);
            }
        }
        assert!(std::ptr::eq(g.absolute_row(4, &mut scratch), live0));
        assert_eq!((g.view(), g.cache.len()), (view, 2));
        assert!(std::ptr::eq(g.cache.as_ptr(), cache_ptr));
        assert_eq!(g.cache[1].cells[2].ch, '中');
    }

    #[test]
    fn large_scroll_respects_history_limit() {
        let mut g = Grid::new(2, 3, 1);
        put_text(&mut g, 0, "A ");
        put_text(&mut g, 1, "B ");
        put_text(&mut g, 2, "C ");
        g.scroll(0, 3, 2, Style::default());
        assert_eq!(g.history.len(), 1);
        g.scroll_view(1);
        expect_text(g.row(0), "B ");
        expect_text(g.row(1), "C ");
        expect_text(g.row(2), "  ");
    }

    #[test]
    fn scroll_full_up_rotates_visible_and_full_history_in_order() {
        let mut g = Grid::new(2, 4, 2);
        put_text(&mut g, 0, "A ");
        put_text(&mut g, 1, "B ");
        g.scroll(0, 4, 2, Style::default());
        assert_eq!(g.history_len(), 2);
        put_text(&mut g, 0, "C ");
        put_text(&mut g, 1, "D ");
        put_text(&mut g, 2, "E ");
        put_text(&mut g, 3, "F ");
        g.scroll(0, 4, 2, Style::default());
        assert_eq!(g.history_len(), 2);
        expect_text(g.live(0), "E ");
        expect_text(g.live(1), "F ");
        expect_text(g.live(2), "  ");
        expect_text(g.live(3), "  ");
        g.scroll_view(2);
        expect_text(g.row(0), "C ");
        expect_text(g.row(1), "D ");
        g.scroll_view(-2);
    }

    #[test]
    fn full_scroll_while_viewing_keeps_content_anchored() {
        let mut g = Grid::new(4, 2, 5);
        put_text(&mut g, 0, "AB  ");
        put_text(&mut g, 1, "CD  ");
        g.scroll(0, 2, 1, Style::default());
        g.scroll_view(1);
        assert_eq!(g.view(), 1);
        expect_text(g.row(0), "AB  ");
        expect_text(g.row(1), "CD  ");
        expect_text(g.live(0), "CD  ");
        g.scroll(0, 2, 1, Style::default());
        assert_eq!(g.view(), 2);
        expect_text(g.row(0), "AB  ");
        expect_text(g.row(1), "CD  ");
    }

    #[test]
    fn scroll_blanks_with_style_and_keeps_margins() {
        let colored = colored();
        let mut g = Grid::new(4, 4, 2);
        put_text(&mut g, 0, "AAAA");
        put_text(&mut g, 1, "BBBB");
        put_text(&mut g, 2, "CCCC");
        put_text(&mut g, 3, "DDDD");
        g.live_mut(1).wrapped = true;
        g.live_mut(2).wrapped = true;

        g.scroll(1, 3, 1, colored);
        expect_text(g.live(0), "AAAA");
        expect_text(g.live(1), "CCCC");
        expect_text(g.live(2), "    ");
        expect_text(g.live(3), "DDDD");
        assert!(
            g.live(2)
                .cells
                .iter()
                .all(|cell| cell.style == colored && cell.width == 1)
        );
        assert!(!g.live(2).wrapped);
        assert!(g.live(1).wrapped);
        assert!(g.history.is_empty());

        g.scroll(1, 3, -1, Style::default());
        expect_text(g.live(1), "    ");
        expect_text(g.live(2), "CCCC");
        assert!(g.live(2).wrapped);
        assert!(g.history.is_empty());

        // Full-screen downward scroll drops bottom rows without touching history.
        g.scroll(0, 4, -2, colored);
        expect_text(g.live(0), "    ");
        expect_text(g.live(1), "    ");
        expect_text(g.live(2), "AAAA");
        expect_text(g.live(3), "    ");
        assert!(
            g.live(0)
                .cells
                .iter()
                .all(|cell| cell.style == colored && cell.width == 1)
        );
        assert!(g.history.is_empty());

        // Full-screen upward scroll stores history and blanks with the style.
        g.scroll(0, 4, 1, colored);
        assert_eq!(g.history.len(), 1);
        assert!(
            history_row(&g, 0)
                .cells
                .iter()
                .all(|cell| cell.style == colored && cell.width == 1)
        );
        expect_text(g.live(0), "    ");
        expect_text(g.live(1), "AAAA");
        expect_text(g.live(2), "    ");
        expect_text(g.live(3), "    ");
        assert!(
            g.live(3)
                .cells
                .iter()
                .all(|cell| cell.style == colored && cell.width == 1)
        );

        // Oversized scroll clamps to the region and history limit.
        g.scroll(0, 4, 99, colored);
        assert_eq!(g.history.len(), 2);
        for y in 0..4 {
            expect_text(g.live(y), "    ");
            assert!(g.live(y).cells.iter().all(|cell| cell.style == colored));
        }
    }

    #[test]
    fn erase_clears_orphaned_wide_halves_and_styles_blanks() {
        let colored = colored();
        let mut g = Grid::new(8, 2, 0);
        put_text(&mut g, 0, "ABCDEFGH");
        g.put(0, 1, '界', 2, Style::default());
        g.put(0, 5, '界', 2, Style::default());

        // Erasing only the spacer blanks the lead too.
        g.erase(0, 2, 3, colored);
        assert_eq!(g.live(0).cells[1].width, 1);
        assert_eq!(g.live(0).cells[1].ch, ' ');
        assert_eq!(g.live(0).cells[1].style, colored);
        assert_eq!(g.live(0).cells[2].width, 1);
        assert_eq!(g.live(0).cells[2].ch, ' ');
        assert_eq!(g.live(0).cells[2].style, colored);
        assert_eq!(g.live(0).cells[3].ch, 'D');
        assert_eq!(g.live(0).cells[5].ch, '界');
        assert_eq!(g.live(0).cells[5].width, 2);
        assert_eq!(g.live(0).cells[6].width, 0);

        // Erasing only the lead blanks the trailing spacer too.
        g.erase(0, 6, 7, Style::default());
        assert_eq!(g.live(0).cells[5].width, 1);
        assert_eq!(g.live(0).cells[5].ch, ' ');
        assert_eq!(g.live(0).cells[6].width, 1);
        assert_eq!(g.live(0).cells[6].ch, ' ');
        assert_eq!(g.live(0).cells[7].ch, 'H');

        // Empty and reversed ranges are no-ops.
        g.erase(0, 0, 1, colored);
        assert_eq!(g.live(0).cells[0].ch, ' ');
        g.erase(0, 4, 4, colored);
        assert_eq!(g.live(0).cells[4].ch, 'E');
        g.erase(0, 6, 2, colored);
        assert_eq!(g.live(0).cells[4].ch, 'E');

        // Erasing the whole row resets the wrap flag.
        g.live_mut(1).wrapped = true;
        put_text(&mut g, 1, "XY");
        g.erase(1, 0, 8, colored);
        expect_text(g.live(1), "        ");
        assert!(!g.live(1).wrapped);
        assert!(g.live(1).cells.iter().all(|cell| cell.style == colored));
    }

    #[test]
    fn insert_and_delete_keep_wide_glyphs_whole() {
        let colored = colored();
        let mut g = Grid::new(7, 1, 0);
        g.put(0, 1, '界', 2, Style::default());
        g.put(0, 3, 'a', 1, Style::default());
        g.put(0, 4, '界', 2, Style::default());
        g.insert(0, 2, 2, colored);
        expect_text(g.live(0), "     a ");
        assert_eq!(g.live(0).cells[1].style, colored);
        assert_eq!(g.live(0).cells[2].style, colored);
        assert_eq!(g.live(0).cells[3].style, colored);
        assert_eq!(g.live(0).cells[4].style, colored);
        assert_eq!(g.live(0).cells[6].style, colored);

        g.put(0, 2, '界', 2, Style::default());
        g.put(0, 4, '界', 2, Style::default());
        g.delete(0, 3, 2, colored);
        expect_text(g.live(0), "       ");
        assert!(g.live(0).cells.iter().all(|cell| cell.width == 1));
        g.put(0, 4, '界', 2, Style::default());
        g.insert(0, 3, 1, Style::default());
        g.delete(0, 1, 3, Style::default());
        assert_eq!(g.live(0).cells[2].ch, '界');
        assert_eq!(g.live(0).cells[2].width, 2);
        assert_eq!(g.live(0).cells[3].width, 0);

        g.live_mut(0).wrapped = true;
        g.delete(0, 0, 99, colored);
        expect_text(g.live(0), "       ");
        assert!(!g.live(0).wrapped);
        assert!(g.live(0).cells.iter().all(|cell| cell.style == colored));

        let mut g = Grid::new(5, 1, 0);
        put_text(&mut g, 0, "ABCDE");
        g.insert(0, 1, 2, Style::default());
        expect_text(g.live(0), "A  BC");
        g.delete(0, 1, 2, Style::default());
        expect_text(g.live(0), "ABC  ");
        g.insert(0, 5, 1, colored);
        expect_text(g.live(0), "ABC  ");
    }

    #[test]
    fn put_clamps_wide_at_right_edge_and_overwrites_halves() {
        let colored = colored();
        let mut g = Grid::new(4, 1, 0);
        g.put(0, 3, '界', 2, colored);
        assert_eq!(g.live(0).cells[3].ch, '界');
        assert_eq!(g.live(0).cells[3].width, 1);
        assert_eq!(g.live(0).cells[3].style, colored);
        g.put(0, 4, 'X', 1, Style::default());
        g.put(0, 0, 'X', 1, Style::default());
        assert_eq!(g.live(0).cells[0].ch, 'X');
        assert_eq!(g.live(0).cells[3].ch, '界');

        let mut g = Grid::new(6, 1, 0);
        g.put(0, 0, '甲', 2, Style::default());
        g.put(0, 2, '乙', 2, Style::default());
        g.put(0, 4, '丙', 2, Style::default());
        g.put(0, 1, '丁', 2, colored);
        assert_eq!(g.live(0).cells[0].width, 1);
        assert_eq!(g.live(0).cells[0].ch, ' ');
        assert_eq!(g.live(0).cells[0].style, colored);
        assert_eq!(g.live(0).cells[1].ch, '丁');
        assert_eq!(g.live(0).cells[1].width, 2);
        assert_eq!(g.live(0).cells[2].width, 0);
        assert_eq!(g.live(0).cells[3].width, 1);
        assert_eq!(g.live(0).cells[3].ch, ' ');
        assert_eq!(g.live(0).cells[3].style, colored);
        assert_eq!(g.live(0).cells[4].ch, '丙');
        assert_eq!(g.live(0).cells[4].width, 2);
        assert_eq!(g.live(0).cells[5].width, 0);

        // Overwriting a wide lead with a narrow glyph blanks its spacer.
        g.put(0, 4, 'Z', 1, Style::default());
        assert_eq!(g.live(0).cells[4].ch, 'Z');
        assert_eq!(g.live(0).cells[4].width, 1);
        assert_eq!(g.live(0).cells[5].ch, ' ');
        assert_eq!(g.live(0).cells[5].width, 1);
    }

    #[test]
    fn resize_reflows_history_wide_glyphs_and_cursor() {
        let colored = colored();
        let mut g = Grid::new(5, 3, 3);
        put_text(&mut g, 0, "ABCD");
        g.live_mut(0).wrapped = true;
        g.put(1, 0, '界', 2, colored);
        g.put(1, 3, 'Z', 1, Style::default());
        g.erase(1, 4, 5, colored);
        put_text(&mut g, 2, "K");
        g.scroll(0, 3, 1, Style::default());
        assert_eq!(g.history.len(), 1);

        let (x, y) = g.resize(3, 3, (3, 0));
        assert_eq!((x, y), (1, 1));
        assert_eq!(g.history.len(), 1);
        assert_eq!(g.live(0).cells[0].ch, 'D');
        assert_eq!(g.live(0).cells[1].ch, '界');
        assert_eq!(g.live(0).cells[1].width, 2);
        assert_eq!(g.live(0).cells[1].style, colored);
        assert_eq!(g.live(0).cells[2].width, 0);
        assert!(g.live(0).wrapped);
        expect_text(g.live(1), " Z ");
        assert_eq!(g.live(1).cells[2].style, colored);
        assert!(!g.live(1).wrapped);
        expect_text(g.live(2), "K  ");
        g.scroll_view(1);
        expect_text(g.row(0), "ABC");
        assert!(g.row(0).wrapped);
        assert_eq!(g.row(1).cells[0].ch, 'D');
        assert_eq!(g.row(1).cells[1].ch, '界');
        assert_eq!(g.row(1).cells[1].width, 2);
        assert_eq!(g.row(1).cells[2].width, 0);
        assert!(g.row(1).wrapped);
        expect_text(g.row(2), " Z ");

        g.scroll_view(-1);
        let (x, y) = g.resize(5, 3, (1, 1));
        assert_eq!((x, y), (3, 1));
        expect_text(g.live(0), "ABCD ");
        assert!(g.live(0).wrapped);
        assert_eq!(g.live(1).cells[0].ch, '界');
        assert_eq!(g.live(1).cells[0].width, 2);
        assert_eq!(g.live(1).cells[0].style, colored);
        assert_eq!(g.live(1).cells[1].width, 0);
        assert_eq!(g.live(1).cells[2].ch, ' ');
        assert_eq!(g.live(1).cells[3].ch, 'Z');
        assert_eq!(g.live(1).cells[4].style, colored);
        expect_text(g.live(2), "K    ");

        let (x, y) = g.resize(9, 3, (3, 1));
        assert_eq!((x, y), (7, 0));
        assert!(!g.live(0).wrapped);
        assert_eq!(g.live(0).cells[0].ch, 'A');
        assert_eq!(g.live(0).cells[3].ch, 'D');
        assert_eq!(g.live(0).cells[4].ch, '界');
        assert_eq!(g.live(0).cells[4].width, 2);
        assert_eq!(g.live(0).cells[4].style, colored);
        assert_eq!(g.live(0).cells[5].width, 0);
        assert_eq!(g.live(0).cells[6].ch, ' ');
        assert_eq!(g.live(0).cells[7].ch, 'Z');
        assert_eq!(g.live(0).cells[8].style, colored);
        expect_text(g.live(1), "K        ");
        expect_text(g.live(2), "         ");
    }

    #[test]
    fn resize_reflow_keeps_hard_lines_separate() {
        let mut g = Grid::new(6, 3, 4);
        put_text(&mut g, 0, "AB");
        put_text(&mut g, 1, "CD");
        let (x, y) = g.resize(3, 3, (1, 1));
        assert_eq!((x, y), (1, 1));
        expect_text(g.live(0), "AB ");
        expect_text(g.live(1), "CD ");
        expect_text(g.live(2), "   ");

        let (x, y) = g.resize(7, 3, (1, 1));
        assert_eq!((x, y), (1, 1));
        expect_text(g.live(0), "AB     ");
        expect_text(g.live(1), "CD     ");
        expect_text(g.live(2), "       ");
    }

    #[test]
    fn resize_height_moves_rows_between_history_and_view() {
        let mut g = Grid::new(4, 4, 2);
        put_text(&mut g, 0, "AAAA");
        put_text(&mut g, 1, "BBBB");
        put_text(&mut g, 2, "CCCC");
        g.live_mut(0).wrapped = true;

        let (x, y) = g.resize(4, 2, (3, 2));
        assert_eq!((x, y), (3, 1));
        assert_eq!(g.history.len(), 1);
        let saved = history_row(&g, 0);
        expect_text(&saved, "AAAA");
        assert!(saved.wrapped);
        expect_text(g.live(0), "BBBB");
        expect_text(g.live(1), "CCCC");

        let (x, y) = g.resize(4, 4, (3, 1));
        assert_eq!((x, y), (3, 2));
        assert!(g.history.is_empty());
        expect_text(g.live(0), "AAAA");
        assert!(g.live(0).wrapped);
        expect_text(g.live(1), "BBBB");
        expect_text(g.live(2), "CCCC");
        expect_text(g.live(3), "    ");
    }

    #[test]
    fn height_shrink_trims_trailing_blank_rows() {
        let mut g = Grid::new(3, 4, 4);
        put_text(&mut g, 0, "A");
        put_text(&mut g, 1, "B");
        let (x, y) = g.resize(3, 2, (0, 1));
        assert_eq!((x, y), (0, 1));
        assert!(g.history.is_empty());
        expect_text(g.live(0), "A  ");
        expect_text(g.live(1), "B  ");
    }

    #[test]
    fn resize_clamps_view_to_new_history() {
        let mut g = Grid::new(2, 2, 4);
        for ch in ['a', 'b', 'c'] {
            g.put(0, 0, ch, 1, Style::default());
            g.scroll(0, 2, 1, Style::default());
        }
        assert_eq!(g.history.len(), 3);
        g.scroll_view(3);
        assert_eq!(g.view(), 3);

        let (x, y) = g.resize(2, 4, (0, 0));
        assert_eq!((x, y), (0, 2));
        assert_eq!(g.history.len(), 1);
        assert_eq!(g.view(), 1);
        expect_text(g.row(0), "a ");
        expect_text(g.row(1), "b ");
        expect_text(g.row(2), "c ");
        expect_text(g.row(3), "  ");
    }

    #[test]
    fn alternate_screen_resize_clips_without_history() {
        let colored = colored();
        let mut g = Grid::new(4, 2, 0);
        put_text(&mut g, 0, "AB");
        g.put(0, 2, '界', 2, colored);
        g.live_mut(0).wrapped = true;
        put_text(&mut g, 1, "CDEF");

        let (x, y) = g.resize(3, 1, (3, 1));
        assert_eq!((x, y), (2, 0));
        expect_text(g.live(0), "AB ");
        assert!(g.live(0).wrapped);
        assert!(g.history.is_empty());

        let (x, y) = g.resize(5, 3, (2, 0));
        assert_eq!((x, y), (2, 0));
        expect_text(g.live(0), "AB   ");
        expect_text(g.live(1), "     ");
        expect_text(g.live(2), "     ");

        g.scroll(0, 3, 1, colored);
        assert!(g.history.is_empty());
        for y in 0..3 {
            expect_text(g.live(y), "     ");
        }
        assert!(
            g.live(0)
                .cells
                .iter()
                .all(|cell| cell.style == Style::default())
        );
        assert!(g.live(2).cells.iter().all(|cell| cell.style == colored));

        // A cut between the two halves of a wide glyph keeps it intact.
        let mut g = Grid::new(4, 1, 0);
        g.put(0, 0, 'A', 1, Style::default());
        g.put(0, 1, '界', 2, colored);
        g.put(0, 3, 'B', 1, Style::default());
        let _ = g.resize(3, 1, (0, 0));
        assert_eq!(g.live(0).cells[1].ch, '界');
        assert_eq!(g.live(0).cells[1].width, 2);
        assert_eq!(g.live(0).cells[2].width, 0);
        let _ = g.resize(2, 1, (0, 0));
        expect_text(g.live(0), "A ");
    }

    #[test]
    fn reflow_one_column_keeps_glyph_and_restores_width() {
        let mut g = Grid::new(3, 2, 2);
        g.put(0, 0, '界', 2, Style::default());
        g.put(0, 2, 'z', 1, Style::default());
        let (x, y) = g.resize(1, 2, (2, 0));
        assert_eq!((x, y), (0, 1));
        assert_eq!(g.live(0).cells.len(), 1);
        assert_eq!(g.live(0).cells[0].ch, '界');
        assert_eq!(g.live(0).cells[0].width, 1);
        assert!(g.live(0).wrapped);
        assert_eq!(g.live(1).cells[0].ch, 'z');
        assert!(!g.live(1).wrapped);

        // Widening back restores the two-column glyph and its spacer.
        let (x, y) = g.resize(3, 2, (0, 1));
        assert_eq!((x, y), (2, 0));
        assert_eq!(g.live(0).cells[0].ch, '界');
        assert_eq!(g.live(0).cells[0].width, 2);
        assert_eq!(g.live(0).cells[1].width, 0);
        assert_eq!(g.live(0).cells[2].ch, 'z');
        assert!(!g.live(0).wrapped);
        expect_text(g.live(1), "   ");
    }

    #[test]
    fn explicit_spaces_track_prints_and_edits() {
        let colored = colored();
        let mut g = Grid::new(5, 1, 0);
        put_text(&mut g, 0, "A  B");
        assert!(!g.live(0).cells[0].explicit_space);
        assert!(g.live(0).cells[1].explicit_space);
        assert!(g.live(0).cells[2].explicit_space);
        assert!(!g.live(0).cells[3].explicit_space);
        assert!(!g.live(0).cells[4].explicit_space);
        assert_eq!(used(g.live(0)), 4);

        // Trailing unused blanks are trimmed, printed trailing spaces are not.
        g.put(0, 4, ' ', 1, Style::default());
        assert!(g.live(0).cells[4].explicit_space);
        assert_eq!(used(g.live(0)), 5);
        g.erase(0, 4, 5, Style::default());
        assert!(!g.live(0).cells[4].explicit_space);
        assert_eq!(used(g.live(0)), 4);

        // Erase and insert produce unused blanks.
        g.erase(0, 1, 2, Style::default());
        assert!(!g.live(0).cells[1].explicit_space);
        g.insert(0, 0, 1, Style::default());
        assert!(!g.live(0).cells[0].explicit_space);
        assert_eq!(g.live(0).cells[1].ch, 'A');
        assert!(!g.live(0).cells[2].explicit_space);
        assert!(g.live(0).cells[3].explicit_space);
        assert_eq!(g.live(0).cells[4].ch, 'B');

        // put records whether the glyph is a printed space.
        g.put(0, 0, ' ', 1, colored);
        assert!(g.live(0).cells[0].explicit_space);
        assert_eq!(g.live(0).cells[0].style, colored);
        g.put(0, 0, 'X', 1, Style::default());
        assert!(!g.live(0).cells[0].explicit_space);

        // Delete shifts the flag with the cell.
        g.delete(0, 1, 1, Style::default());
        assert!(!g.live(0).cells[1].explicit_space);
        assert!(g.live(0).cells[2].explicit_space);
        assert_eq!(g.live(0).cells[3].ch, 'B');
        assert!(!g.live(0).cells[4].explicit_space);

        // Whole-row erase clears flags.
        g.put(0, 4, ' ', 1, Style::default());
        g.erase(0, 0, 5, colored);
        assert!(g.live(0).cells.iter().all(|cell| !cell.explicit_space));
        assert!(g.live(0).cells.iter().all(|cell| cell.style == colored));
    }

    #[test]
    fn reflow_preserves_printed_trailing_spaces() {
        let mut g = Grid::new(6, 2, 1);
        put_text(&mut g, 0, "abcd  ");
        put_text(&mut g, 1, "Z");
        assert!(g.live(0).cells[4].explicit_space);
        assert!(g.live(0).cells[5].explicit_space);

        let (x, y) = g.resize(2, 2, (0, 1));
        assert_eq!((x, y), (0, 1));
        assert_eq!(g.history.len(), 1);
        let saved = history_row(&g, 0);
        expect_text(&saved, "cd");
        assert!(saved.wrapped);
        expect_text(g.live(0), "  ");
        assert!(g.live(0).cells.iter().all(|cell| cell.explicit_space));
        assert!(!g.live(0).wrapped);
        expect_text(g.live(1), "Z ");
        assert!(!g.live(1).cells[1].explicit_space);

        let (x, y) = g.resize(4, 2, (0, 1));
        assert_eq!((x, y), (0, 1));
        assert!(g.history.is_empty());
        expect_text(g.live(0), "cd  ");
        assert!(!g.live(0).cells[0].explicit_space);
        assert!(!g.live(0).cells[1].explicit_space);
        assert!(g.live(0).cells[2].explicit_space);
        assert!(g.live(0).cells[3].explicit_space);
        assert!(!g.live(0).wrapped);
        expect_text(g.live(1), "Z   ");
        assert!(g.live(1).cells[1..].iter().all(|cell| !cell.explicit_space));
    }

    #[test]
    fn reflow_keeps_space_before_wrapped_wide_glyph() {
        let mut g = Grid::new(5, 2, 2);
        put_text(&mut g, 0, "AB ");
        g.put(0, 3, '界', 2, Style::default());
        assert!(g.live(0).cells[2].explicit_space);

        // Shrinking moves the wide glyph to the next wrapped row while the
        // printed space stays at the end of the previous row.
        let (x, y) = g.resize(4, 2, (2, 0));
        assert_eq!((x, y), (2, 0));
        assert!(g.live(0).wrapped);
        assert_eq!(g.live(0).cells[0].ch, 'A');
        assert_eq!(g.live(0).cells[1].ch, 'B');
        assert_eq!(g.live(0).cells[2].ch, ' ');
        assert!(g.live(0).cells[2].explicit_space);
        assert_eq!(g.live(0).cells[3].ch, ' ');
        assert!(!g.live(0).cells[3].explicit_space);
        assert_eq!(g.live(1).cells[0].ch, '界');
        assert_eq!(g.live(1).cells[0].width, 2);
        assert_eq!(g.live(1).cells[1].width, 0);
        assert!(!g.live(1).cells[2].explicit_space);
        assert!(!g.live(1).wrapped);

        // Widening rejoins the logical line without losing the space or
        // splitting the wide glyph.
        let (x, y) = g.resize(5, 2, (2, 0));
        assert_eq!((x, y), (2, 0));
        assert!(!g.live(0).wrapped);
        assert_eq!(g.live(0).cells[0].ch, 'A');
        assert_eq!(g.live(0).cells[1].ch, 'B');
        assert_eq!(g.live(0).cells[2].ch, ' ');
        assert!(g.live(0).cells[2].explicit_space);
        assert_eq!(g.live(0).cells[3].ch, '界');
        assert_eq!(g.live(0).cells[3].width, 2);
        assert_eq!(g.live(0).cells[4].width, 0);
        expect_text(g.live(1), "     ");

        // A printed space in the last column before a wide glyph wrapped to
        // the next row is content, not the unused wide-glyph gap.
        let mut g = Grid::new(4, 2, 2);
        put_text(&mut g, 0, "ABC ");
        g.live_mut(0).wrapped = true;
        g.put(1, 0, '界', 2, Style::default());
        g.put(1, 2, 'Z', 1, Style::default());
        assert!(g.live(0).cells[3].explicit_space);
        let (x, y) = g.resize(6, 2, (3, 0));
        assert_eq!((x, y), (3, 0));
        assert_eq!(g.live(0).cells[0].ch, 'A');
        assert_eq!(g.live(0).cells[1].ch, 'B');
        assert_eq!(g.live(0).cells[2].ch, 'C');
        assert_eq!(g.live(0).cells[3].ch, ' ');
        assert!(g.live(0).cells[3].explicit_space);
        assert_eq!(g.live(0).cells[4].ch, '界');
        assert_eq!(g.live(0).cells[4].width, 2);
        assert_eq!(g.live(0).cells[5].width, 0);
        assert!(g.live(0).wrapped);
        expect_text(g.live(1), "Z     ");
    }

    #[test]
    fn write_ascii_matches_put_and_preserves_boundaries() {
        let colored = colored();
        let mut g = Grid::new(8, 1, 0);
        g.write_ascii(0, 0, b"A B ", Style::default());
        expect_text(g.live(0), "A B     ");
        assert!(!g.live(0).cells[0].explicit_space);
        assert!(g.live(0).cells[1].explicit_space);
        assert!(g.live(0).cells[3].explicit_space);
        assert_eq!(used(g.live(0)), 4);

        let mut batch = Grid::new(6, 1, 0);
        let mut single = Grid::new(6, 1, 0);
        for grid in [&mut batch, &mut single] {
            grid.put(0, 0, '甲', 2, colored);
            grid.put(0, 2, '乙', 2, colored);
            grid.put(0, 4, '丙', 2, colored);
        }
        batch.write_ascii(0, 1, b"ab", Style::default());
        single.put(0, 1, 'a', 1, Style::default());
        single.put(0, 2, 'b', 1, Style::default());
        assert_eq!(batch.live(0), single.live(0));
        assert_eq!(batch.live(0).cells[0].width, 1);
        assert_eq!(batch.live(0).cells[0].ch, ' ');
        assert_eq!(batch.live(0).cells[1].ch, 'a');
        assert_eq!(batch.live(0).cells[2].ch, 'b');
        assert_eq!(batch.live(0).cells[3].width, 1);
        assert_eq!(batch.live(0).cells[3].ch, ' ');
        assert_eq!(batch.live(0).cells[4].ch, '丙');
        assert_eq!(batch.live(0).cells[4].width, 2);
        assert_eq!(batch.live(0).cells[5].width, 0);

        let mut g = Grid::new(4, 1, 0);
        g.put(0, 0, '界', 2, colored);
        g.live_mut(0).cells[2].extra.push('\u{301}');
        g.write_ascii(0, 2, b"XYZW", colored);
        assert_eq!(g.live(0).cells[0].ch, '界');
        assert_eq!(g.live(0).cells[0].width, 2);
        assert_eq!(g.live(0).cells[1].width, 0);
        assert_eq!(g.live(0).cells[2].ch, 'X');
        assert_eq!(g.live(0).cells[2].style, colored);
        assert!(g.live(0).cells[2].extra.is_empty());
        assert_eq!(g.live(0).cells[3].ch, 'Y');
        g.write_ascii(0, 4, b"Q", Style::default());
        g.write_ascii(0, 0, b"", Style::default());
        assert_eq!(g.live(0).cells[3].ch, 'Y');
        g.write_ascii(0, 2, b" Z", colored);
        assert_eq!(g.live(0).cells[2].ch, ' ');
        assert!(g.live(0).cells[2].explicit_space);
        assert_eq!(g.live(0).cells[2].style, colored);
        assert_eq!(g.live(0).cells[3].ch, 'Z');
        assert!(!g.live(0).cells[3].explicit_space);
    }

    #[test]
    fn compressed_history_memory_and_viewport_cache() {
        let mut g = Grid::new(80, 24, 6000);
        for i in 0..5000 {
            let line = format!("{i:05}");
            g.write_ascii(0, 0, line.as_bytes(), Style::default());
            g.scroll(0, 24, 1, Style::default());
        }
        assert_eq!(g.history_len(), 5000);
        assert!(g.history.iter().all(|saved| matches!(
            saved,
            Saved::Ascii { bytes, wrapped: false, .. } if bytes.len() == 5
        )));
        let stored: usize = g
            .history
            .iter()
            .map(|saved| {
                std::mem::size_of::<Saved>()
                    + match saved {
                        Saved::Ascii { bytes, .. } => bytes.len(),
                        Saved::Wide { chars, .. } => chars.len() * std::mem::size_of::<char>(),
                        Saved::Rich { cells, .. } => cells.len() * std::mem::size_of::<Cell>(),
                    }
            })
            .sum();
        let full = 5000 * 80 * std::mem::size_of::<Cell>();
        assert!(
            stored * 10 < full,
            "stored {stored} bytes should be far below {full} bytes"
        );

        g.scroll_view(5000);
        assert_eq!(g.view(), 5000);
        assert_eq!(g.cache.len(), g.rows);
        expect_prefix(g.row(0), "00000");
        expect_prefix(g.row(1), "00001");
        expect_prefix(g.row(23), "00023");
        g.scroll_view(-4999);
        assert_eq!(g.view(), 1);
        assert_eq!(g.cache.len(), 1);
        expect_prefix(g.row(0), "04999");
        assert_eq!(g.row(1).cells.len(), 80);
        assert!(g.row(1).cells.iter().all(is_blank));

        let colored = colored();
        let mut g = Grid::new(80, 2, 10);
        g.put(0, 0, 'X', 1, colored);
        g.put(0, 3, '界', 2, colored);
        g.scroll(0, 2, 1, Style::default());
        match &g.history[0] {
            Saved::Rich { cells, wrapped } => {
                assert!(!wrapped);
                assert_eq!(cells.len(), 5);
            }
            Saved::Ascii { .. } => panic!("styled row must be rich"),
            Saved::Wide { .. } => panic!("styled row must be rich"),
        }
        let mut g = Grid::new(80, 1, 10);
        g.write_ascii(0, 0, b"hi  ", Style::default());
        g.scroll(0, 1, 1, Style::default());
        match &g.history[0] {
            Saved::Ascii { bytes, wrapped, .. } => {
                assert_eq!(bytes, b"hi  ");
                assert!(!wrapped);
            }
            Saved::Rich { .. } => panic!("printed spaces are plain ASCII"),
            Saved::Wide { .. } => panic!("printed spaces are plain ASCII"),
        }
    }

    #[test]
    fn fast_resize_toggles_short_lines_without_reencoding_history() {
        let mut g = Grid::new(80, 24, 6000);
        for i in 0..5000 {
            let line = format!("{i:05}");
            g.write_ascii(0, 0, line.as_bytes(), Style::default());
            g.scroll(0, 24, 1, Style::default());
        }
        let cursor = (2, 5);
        for cols in [120, 40, 80, 200, 30, 80, 120, 80] {
            let (x, y) = g.resize(cols, 24, cursor);
            assert_eq!((x, y), cursor);
            assert_eq!(g.cols, cols);
            assert_eq!(g.rows, 24);
            assert_eq!(g.history_len(), 5000);
            assert!(g.history.iter().all(|saved| matches!(
                saved,
                Saved::Ascii { bytes, wrapped: false, .. } if bytes.len() == 5
            )));
            assert_eq!(g.live(0).cells.len(), cols);
            g.scroll_view(5000);
            expect_prefix(g.row(0), "00000");
            expect_prefix(g.row(23), "00023");
            g.scroll_view(-4999);
            expect_prefix(g.row(0), "04999");
            g.scroll_view(-1);
            assert_eq!(g.view(), 0);
        }
    }

    #[test]
    fn history_fit_width_cache_hits_and_invalidates() {
        let mut g = Grid::new(8, 2, 4);
        put_text(&mut g, 0, "12345");
        g.scroll(0, 2, 1, Style::default());
        assert_eq!(g.history_fit_width, None);

        let (x, y) = g.resize(7, 2, (0, 0));
        assert_eq!((x, y), (0, 0));
        assert_eq!(g.cols, 7);
        assert_eq!(g.history_fit_width, Some(5));
        let _ = g.resize(12, 2, (0, 0));
        assert_eq!(g.history_fit_width, Some(5));
        let _ = g.resize(5, 2, (0, 0));
        assert_eq!(g.cols, 5);
        assert_eq!(g.history_fit_width, Some(5));

        // Viewport scrolling does not invalidate the history width cache.
        g.scroll_view(1);
        assert_eq!(g.history_fit_width, Some(5));
        g.scroll_view(-1);

        // Cache hits still validate all live rows.
        g.mark_wrapped(0);
        assert!(!g.fits(10));
        g.live_mut(0).wrapped = false;
        assert!(g.fits(10));

        // Scrolling changes history and forces a rescan of its maximum width.
        let _ = g.resize(10, 2, (0, 0));
        assert_eq!(g.history_fit_width, Some(5));
        g.write_ascii(0, 0, b"0123456789", Style::default());
        g.scroll(0, 2, 1, Style::default());
        assert_eq!(g.history_fit_width, None);
        assert!(!g.fits(9));
        assert_eq!(g.history_fit_width, None);
        assert!(g.fits(10));
        assert_eq!(g.history_fit_width, Some(10));

        // Clearing history resets the proven width.
        g.clear_history();
        assert_eq!(g.history_fit_width, None);
        assert!(g.fits(9));
        assert_eq!(g.history_fit_width, Some(0));
    }

    #[test]
    fn history_fit_width_cache_handles_wrap_wide_and_clipping() {
        // Wrapped history never takes the fast path and is not cached.
        let mut g = Grid::new(4, 2, 4);
        put_text(&mut g, 0, "AB");
        g.mark_wrapped(0);
        g.scroll(0, 2, 1, Style::default());
        assert!(!g.fits(10));
        assert_eq!(g.history_fit_width, None);
        let _ = g.resize(5, 2, (0, 0));
        assert_eq!(g.history_fit_width, None);

        // A wide row fits at its exact width; shrinking via resize_fixed clips
        // history, clears the cache, and the next check rescans.
        let mut g = Grid::new(16, 1, 4);
        let chars = ['中', '文', '日', '本', '語', '漢', '字', '東'];
        g.write_wide(0, 0, &chars, Style::default());
        g.scroll(0, 1, 1, Style::default());
        assert!(g.fits(16));
        assert_eq!(g.history_fit_width, Some(16));
        assert!(!g.fits(15));
        let ((_, _), _) = g.resize_fixed(15, 1, (0, 0));
        assert_eq!(g.history_fit_width, None);
        assert!(g.fits(15));
        assert_eq!(g.history_fit_width, Some(14));
        let ((_, _), _) = g.resize_fixed(15, 2, (0, 0));
        assert_eq!(g.history_fit_width, None);
        assert!(g.fits(15));
        assert_eq!(g.history_fit_width, Some(0));

        // A rich history row ending in a wide lead stays ineligible.
        let mut g = Grid::new(4, 1, 4);
        g.history.push_back(Saved::Rich {
            cells: vec![Cell {
                ch: '界',
                width: 2,
                ..Cell::default()
            }],
            wrapped: false,
        });
        assert!(!g.fits(8));
        assert_eq!(g.history_fit_width, None);
    }

    #[test]
    fn fast_resize_keeps_wide_glyphs_and_falls_back_to_reflow() {
        let colored = colored();
        let mut g = Grid::new(6, 2, 2);
        g.put(0, 0, '界', 2, colored);
        g.put(0, 2, 'Z', 1, Style::default());
        g.scroll(0, 2, 1, Style::default());
        assert_eq!(g.history_len(), 1);
        let (x, y) = g.resize(10, 2, (0, 0));
        assert_eq!((x, y), (0, 0));
        match &g.history[0] {
            Saved::Rich { cells, .. } => assert_eq!(cells.len(), 3),
            Saved::Ascii { .. } => panic!("wide glyph row must be rich"),
            Saved::Wide { .. } => panic!("wide glyph row must be rich"),
        }
        g.scroll_view(1);
        assert_eq!(g.row(0).cells[0].ch, '界');
        assert_eq!(g.row(0).cells[0].width, 2);
        assert_eq!(g.row(0).cells[1].width, 0);
        assert_eq!(g.row(0).cells[2].ch, 'Z');
        g.scroll_view(-1);
        let (x, y) = g.resize(4, 2, (0, 0));
        assert_eq!((x, y), (0, 0));
        g.scroll_view(1);
        assert_eq!(g.row(0).cells[0].ch, '界');
        assert_eq!(g.row(0).cells[0].width, 2);
        assert_eq!(g.row(0).cells[2].ch, 'Z');
        g.scroll_view(-1);
        let (x, y) = g.resize(2, 2, (0, 0));
        assert_eq!((x, y), (0, 0));
        g.scroll_view(2);
        assert_eq!(g.row(0).cells[0].ch, '界');
        assert_eq!(g.row(0).cells[0].width, 2);
        assert!(g.row(0).wrapped);
        assert_eq!(g.row(1).cells[0].ch, 'Z');
        assert!(!g.row(1).wrapped);
        assert_eq!(g.view(), 2);
    }

    #[test]
    fn resize_fixed_retains_history_and_clips_without_reflow() {
        let colored = colored();
        let mut g = Grid::new(8, 3, 3);
        g.write_ascii(0, 0, b"ABCDEFGH", Style::default());
        g.write_ascii(1, 0, b"IJ", Style::default());
        g.write_ascii(2, 0, b"K", Style::default());
        g.live_mut(1).wrapped = true;
        g.scroll(0, 3, 1, Style::default());
        assert_eq!(g.history_len(), 1);

        let ((x, y), shift) = g.resize_fixed(4, 3, (1, 1));
        assert_eq!((x, y), (1, 1));
        assert_eq!(shift, 0);
        assert_eq!(g.history_len(), 1);
        expect_text(g.live(0), "IJ  ");
        assert!(g.live(0).wrapped);
        expect_text(g.live(1), "K   ");
        g.scroll_view(1);
        expect_text(g.row(0), "ABCD");
        g.scroll_view(-1);

        let ((x, y), shift) = g.resize_fixed(4, 1, (1, 1));
        assert_eq!((x, y), (1, 0));
        assert_eq!(shift, 1);
        assert_eq!(g.history_len(), 2);
        expect_text(g.live(0), "K   ");
        g.scroll_view(1);
        expect_text(g.row(0), "IJ  ");
        assert!(g.row(0).wrapped);
        g.scroll_view(-1);

        let ((x, y), shift) = g.resize_fixed(4, 2, (1, 0));
        assert_eq!((x, y), (1, 1));
        assert_eq!(shift, -1);
        assert_eq!(g.history_len(), 1);
        g.scroll_view(1);
        expect_text(g.row(0), "ABCD");
        expect_text(g.row(1), "IJ  ");
        assert!(g.row(1).wrapped);
        g.scroll_view(-1);

        let ((x, y), shift) = g.resize_fixed(6, 2, (1, 1));
        assert_eq!((x, y), (1, 1));
        assert_eq!(shift, 0);
        assert_eq!(g.history_len(), 1);
        expect_text(g.live(0), "IJ    ");
        expect_text(g.live(1), "K     ");
        g.scroll_view(1);
        expect_text(g.row(0), "ABCD  ");
        expect_text(g.row(1), "IJ    ");
        g.scroll_view(-1);

        let mut g = Grid::new(6, 1, 2);
        g.write_ascii(0, 0, b"A", Style::default());
        g.put(0, 1, '界', 2, colored);
        g.write_ascii(0, 3, b"B", Style::default());
        g.scroll(0, 1, 1, Style::default());
        assert_eq!(g.history_len(), 1);
        let ((_, _), shift) = g.resize_fixed(2, 1, (0, 0));
        assert_eq!(shift, 0);
        g.scroll_view(1);
        expect_text(g.row(0), "A ");
        g.scroll_view(-1);
        let ((_, _), shift) = g.resize_fixed(4, 1, (0, 0));
        assert_eq!(shift, 0);
        g.scroll_view(1);
        expect_text(g.row(0), "A   ");
        g.scroll_view(-1);
    }

    #[test]
    fn resize_fixed_reports_real_shift_with_full_history() {
        let mut g = Grid::new(3, 4, 4);
        for i in 0..4 {
            let line = [b'0' + i as u8, b' ', b' '];
            g.write_ascii(0, 0, &line, Style::default());
            g.scroll(0, 4, 1, Style::default());
        }
        assert_eq!(g.history_len(), 4);
        g.write_ascii(3, 0, b"A  ", Style::default());
        g.scroll_view(4);
        assert_eq!(g.view(), 4);
        expect_prefix(g.row(0), "0  ");

        // Shrinking height with full history still reports the true scroll-up
        // even though `history_len` stays at its limit.
        let ((x, y), shift) = g.resize_fixed(3, 3, (0, 3));
        assert_eq!((x, y), (0, 2));
        assert_eq!(shift, 1);
        assert_eq!(g.history_len(), 4);
        expect_text(g.live(0), "   ");
        expect_text(g.live(1), "   ");
        expect_text(g.live(2), "A  ");
        assert_eq!(g.view(), 4);
        expect_prefix(g.row(0), "1  ");
        expect_prefix(g.row(1), "2  ");
        expect_prefix(g.row(2), "3  ");

        // Growing height pulls history rows down into the viewport.
        let ((x, y), shift) = g.resize_fixed(3, 5, (0, 2));
        assert_eq!((x, y), (0, 4));
        assert_eq!(shift, -2);
        assert_eq!(g.history_len(), 2);
        expect_text(g.live(0), "3  ");
        expect_text(g.live(4), "A  ");
        assert_eq!(g.view(), 2);
        expect_prefix(g.row(0), "1  ");
        expect_prefix(g.row(1), "2  ");
        expect_prefix(g.row(2), "3  ");

        // Alternate screen clipping reports no shift.
        let mut g = Grid::new(4, 4, 0);
        g.write_ascii(0, 0, b"ABCD", Style::default());
        let ((x, y), shift) = g.resize_fixed(3, 2, (3, 3));
        assert_eq!((x, y), (2, 1));
        assert_eq!(shift, 0);
        expect_text(g.live(0), "ABC");
    }

    #[test]
    fn small_history_limit_handles_resize_boundaries() {
        let mut g = Grid::new(3, 4, 2);
        g.write_ascii(0, 0, b"AAA", Style::default());
        g.write_ascii(1, 0, b"BBB", Style::default());
        g.write_ascii(2, 0, b"CCC", Style::default());
        g.write_ascii(3, 0, b"DDD", Style::default());
        g.scroll(0, 4, 3, Style::default());
        assert_eq!(g.history_len(), 2);
        g.scroll_view(2);
        expect_text(g.row(0), "BBB");
        expect_text(g.row(1), "CCC");
        expect_text(g.row(2), "DDD");
        g.scroll_view(-2);

        let (x, y) = g.resize(3, 1, (0, 0));
        assert_eq!((x, y), (0, 0));
        assert_eq!(g.history_len(), 2);
        expect_text(g.live(0), "DDD");

        let (x, y) = g.resize(3, 6, (0, 0));
        assert_eq!((x, y), (0, 2));
        assert_eq!(g.history_len(), 0);
        expect_text(g.live(0), "BBB");
        expect_text(g.live(1), "CCC");
        expect_text(g.live(2), "DDD");
        expect_text(g.live(3), "   ");
        expect_text(g.live(4), "   ");
        expect_text(g.live(5), "   ");

        let mut g = Grid::new(3, 4, 1);
        g.write_ascii(0, 0, b"AAA", Style::default());
        g.write_ascii(1, 0, b"BBB", Style::default());
        g.write_ascii(2, 0, b"CCC", Style::default());
        g.write_ascii(3, 0, b"DDD", Style::default());
        g.scroll(0, 4, 3, Style::default());
        assert_eq!(g.history_len(), 1);
        g.scroll_view(1);
        expect_text(g.row(0), "CCC");
        g.scroll_view(-1);
        let (x, y) = g.resize(3, 1, (0, 3));
        assert_eq!((x, y), (0, 0));
        assert_eq!(g.history_len(), 1);
        assert_eq!(g.history[0].width(), 0);
        expect_text(g.live(0), "   ");
        g.scroll_view(1);
        expect_text(g.row(0), "   ");
    }

    #[test]
    fn scroll_reuses_anchored_cache_and_scroll_view_anchors() {
        let mut g = Grid::new(2, 4, 10);
        for i in 0..4 {
            let line = [b'0' + i as u8, b' '];
            g.write_ascii(0, 0, &line, Style::default());
            g.scroll(0, 4, 1, Style::default());
        }
        assert_eq!(g.history_len(), 4);
        g.scroll_view(3);
        assert_eq!(g.cache.len(), 3);
        expect_prefix(g.row(0), "1 ");
        expect_prefix(g.row(1), "2 ");
        expect_prefix(g.row(2), "3 ");
        expect_text(g.row(3), "  ");

        g.write_ascii(0, 0, b"4 ", Style::default());
        g.scroll(0, 4, 1, Style::default());
        assert_eq!(g.view(), 4);
        assert_eq!(g.cache.len(), 4);
        expect_prefix(g.row(0), "1 ");
        expect_prefix(g.row(1), "2 ");
        expect_prefix(g.row(2), "3 ");
        expect_prefix(g.row(3), "4 ");

        g.cache[0].cells[0].ch = 'X';
        g.write_ascii(0, 0, b"5 ", Style::default());
        g.scroll(0, 4, 1, Style::default());
        assert_eq!(g.view(), 5);
        assert_eq!(g.cache.len(), 4);
        assert_eq!(g.row(0).cells[0].ch, 'X');
        assert_eq!(history_row(&g, 1).cells[0].ch, '1');

        let mut g = Grid::new(2, 2, 4);
        for i in 0..4 {
            let line = [b'0' + i as u8, b' '];
            g.write_ascii(0, 0, &line, Style::default());
            g.scroll(0, 2, 1, Style::default());
        }
        assert_eq!(g.history_len(), 4);
        g.scroll_view(3);
        assert_eq!(g.cache.len(), 2);
        g.cache[0].cells[0].ch = 'X';
        g.write_ascii(0, 0, b"4 ", Style::default());
        g.scroll(0, 2, 1, Style::default());
        assert_eq!(g.view(), 4);
        assert_eq!(g.cache.len(), 2);
        assert_eq!(g.row(0).cells[0].ch, 'X');
        assert_eq!(history_row(&g, 0).cells[0].ch, '1');
        g.write_ascii(0, 0, b"5 ", Style::default());
        g.scroll(0, 2, 1, Style::default());
        assert_eq!(g.view(), 4);
        assert_eq!(g.row(0).cells[0].ch, '2');
        expect_prefix(g.row(1), "3 ");

        let mut g = Grid::new(2, 2, 10);
        for i in 0..3 {
            let line = [b'0' + i as u8, b' '];
            g.write_ascii(0, 0, &line, Style::default());
            g.scroll(0, 2, 1, Style::default());
        }
        g.scroll_view(2);
        expect_prefix(g.row(0), "1 ");
        expect_prefix(g.row(1), "2 ");
        g.scroll_view(-2);
        assert_eq!(g.view(), 0);
        assert!(g.cache.is_empty());
        expect_text(g.row(0), "  ");
        expect_text(g.row(1), "  ");
        g.scroll_view(1);
        expect_prefix(g.row(0), "2 ");
        expect_text(g.row(1), "  ");
        g.scroll_view(1);
        expect_prefix(g.row(0), "1 ");
        expect_prefix(g.row(1), "2 ");
    }

    #[test]
    fn reflow_keeps_wide_glyph_after_wrapped_history_row() {
        let colored = colored();
        let mut g = Grid::new(4, 2, 4);
        put_text(&mut g, 0, "AB ");
        g.live_mut(0).wrapped = true;
        g.put(1, 0, '界', 2, colored);
        g.scroll(0, 2, 1, Style::default());
        g.scroll(0, 2, 1, Style::default());
        assert_eq!(g.history_len(), 2);
        let _ = g.resize(6, 2, (0, 0));
        g.scroll_view(1);
        let row = g.row(0);
        assert_eq!(row.cells[0].ch, 'A');
        assert_eq!(row.cells[1].ch, 'B');
        assert_eq!(row.cells[2].ch, ' ');
        assert!(row.cells[2].explicit_space);
        assert_eq!(row.cells[3].ch, '界');
        assert_eq!(row.cells[3].width, 2);
        assert_eq!(row.cells[4].width, 0);
        assert!(!row.wrapped);
    }

    #[test]
    fn write_ascii_overwrites_overlap_and_erase_past_used_is_safe() {
        let mut g = Grid::new(8, 1, 0);
        g.write_ascii(0, 0, b"abc", Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Ascii { bytes, .. } if bytes == b"abc"));
        g.write_ascii(0, 1, b"XYZ", Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Ascii { bytes, .. } if bytes == b"aXYZ"));
        expect_text(g.live(0), "aXYZ    ");
        g.write_ascii(0, 1, b"Q", Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Ascii { bytes, .. } if bytes == b"aQYZ"));

        g.erase(0, 0, 8, Style::default());
        g.write_ascii(0, 2, b"A B", Style::default());
        assert!(matches!(
            &g.visible[0],
            LiveRow::Ascii { bytes, .. } if bytes == &[HOLE, HOLE, b'A', b' ', b'B']
        ));
        let row = g.live(0);
        assert!(is_blank(&row.cells[0]));
        assert!(is_blank(&row.cells[1]));
        assert_eq!(row.cells[2].ch, 'A');
        assert_eq!(row.cells[3].ch, ' ');
        assert!(row.cells[3].explicit_space);
        assert_eq!(row.cells[4].ch, 'B');

        // Cached expansion stays in sync with compact edits.
        g.put(0, 2, 'Z', 1, Style::default());
        assert!(matches!(
            &g.visible[0],
            LiveRow::Ascii { bytes, .. } if bytes == &[HOLE, HOLE, b'Z', b' ', b'B']
        ));
        assert_eq!(g.live(0).cells[2].ch, 'Z');
        g.erase(0, 2, 4, Style::default());
        assert!(matches!(
            &g.visible[0],
            LiveRow::Ascii { bytes, .. } if bytes == &[HOLE, HOLE, HOLE, HOLE, b'B']
        ));
        assert!(is_blank(&g.live(0).cells[2]));
        assert!(is_blank(&g.live(0).cells[3]));
        assert_eq!(g.live(0).cells[4].ch, 'B');

        let mut g = Grid::new(10, 1, 0);
        g.write_ascii(0, 0, b"abcd", Style::default());
        let _ = g.live(0);
        g.erase(0, 6, 10, Style::default());
        expect_prefix(g.live(0), "abcd");
        assert_eq!(used(g.live(0)), 4);
        g.erase(0, 2, 10, Style::default());
        expect_prefix(g.live(0), "ab");
        assert_eq!(used(g.live(0)), 2);
        assert!(is_blank(&g.live(0).cells[2]));
        g.write_ascii(0, 2, b"xy", Style::default());
        expect_prefix(g.live(0), "abxy");
        g.erase(0, 8, 10, Style::default());
        expect_prefix(g.live(0), "abxy");
    }

    #[test]
    fn deferred_live_rows_roundtrip_history_and_reflow() {
        let mut g = Grid::new(6, 2, 4);
        assert!(matches!(
            &g.visible[0],
            LiveRow::Ascii { bytes, expanded, .. } if bytes.is_empty() && expanded.get().is_none()
        ));
        let blank_ptr = g.live(0).cells.as_ptr();
        assert_eq!(g.live(1).cells.as_ptr(), blank_ptr);
        assert!(matches!(
            &g.visible[0],
            LiveRow::Ascii { expanded, .. } if expanded.get().is_none()
        ));

        g.write_ascii(0, 2, b"A B", Style::default());
        g.mark_wrapped(0);
        assert!(matches!(
            &g.visible[0],
            LiveRow::Ascii { bytes, wrapped: true, .. }
                if bytes == &[HOLE, HOLE, b'A', b' ', b'B']
        ));
        let row = g.live(0);
        assert!(row.wrapped);
        assert!(is_blank(&row.cells[0]));
        assert!(is_blank(&row.cells[1]));
        assert_eq!(row.cells[2].ch, 'A');
        assert_eq!(row.cells[3].ch, ' ');
        assert!(row.cells[3].explicit_space);
        assert_eq!(row.cells[4].ch, 'B');
        assert!(matches!(g.visible[0], LiveRow::Ascii { .. }));

        g.scroll(0, 2, 1, Style::default());
        assert_eq!(g.history_len(), 1);
        match &g.history[0] {
            Saved::Ascii { bytes, wrapped, .. } => {
                assert_eq!(bytes, &[HOLE, HOLE, b'A', b' ', b'B']);
                assert!(wrapped);
            }
            Saved::Rich { .. } => panic!("deferred ASCII should stay compact"),
            Saved::Wide { .. } => panic!("deferred ASCII should stay compact"),
        }
        g.scroll_view(1);
        let row = g.row(0);
        assert!(is_blank(&row.cells[0]));
        assert!(is_blank(&row.cells[1]));
        assert_eq!(row.cells[2].ch, 'A');
        assert!(row.cells[3].explicit_space);
        assert_eq!(row.cells[4].ch, 'B');
        assert!(row.wrapped);
        g.scroll_view(-1);

        let mut r = Grid::new(4, 2, 2);
        r.write_ascii(0, 0, b"AB C", Style::default());
        let (x, y) = r.resize(2, 2, (0, 0));
        assert_eq!((x, y), (0, 0));
        assert!(r.live(0).wrapped);
        expect_text(r.live(0), "AB");
        expect_text(r.live(1), " C");
        assert!(r.live(1).cells[0].explicit_space);

        let colored = colored();
        let mut g = Grid::new(6, 2, 4);
        g.put(0, 0, 'X', 1, colored);
        g.live_mut(0).cells[0].extra.push('\u{301}');
        g.put(0, 1, '界', 2, colored);
        g.write_ascii(0, 3, b" Z", colored);
        g.mark_wrapped(0);
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        g.scroll(0, 2, 1, Style::default());
        assert_eq!(g.history_len(), 1);
        match &g.history[0] {
            Saved::Rich { cells, wrapped } => {
                assert_eq!(cells.len(), 5);
                assert!(wrapped);
            }
            Saved::Ascii { .. } => panic!("styled wide row must stay rich"),
            Saved::Wide { .. } => panic!("styled wide row must stay rich"),
        }
        g.scroll_view(1);
        let row = g.row(0);
        assert_eq!(row.cells[0].ch, 'X');
        assert_eq!(&*row.cells[0].extra, "\u{301}");
        assert_eq!(row.cells[0].style, colored);
        assert_eq!(row.cells[1].ch, '界');
        assert_eq!(row.cells[1].width, 2);
        assert_eq!(row.cells[2].width, 0);
        assert_eq!(row.cells[3].ch, ' ');
        assert_eq!(row.cells[3].style, colored);
        assert!(row.wrapped);
        g.scroll_view(-1);
        let ((_, _), _) = g.resize_fixed(6, 3, (0, 0));
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        let row = g.live(0);
        assert_eq!(row.cells[0].ch, 'X');
        assert_eq!(&*row.cells[0].extra, "\u{301}");
        assert_eq!(row.cells[1].ch, '界');
        assert_eq!(row.cells[3].ch, ' ');
        assert!(row.wrapped);
    }

    #[test]
    fn cleared_rich_rows_return_to_deferred_ascii_and_reuse_buffers() {
        let colored = colored();
        let mut g = Grid::new(8, 2, 8);
        g.write_wide(0, 0, &['界', '中'], colored);
        g.put(1, 0, 'X', 1, colored);
        g.scroll(0, 2, 2, Style::default());
        assert_eq!(g.history_len(), 2);
        assert!(matches!(&g.history[0], Saved::Rich { cells, .. } if cells.len() == 4));
        // Default-style blanking keeps rich rows rich in place.
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        assert!(matches!(g.visible[1], LiveRow::Rich { .. }));
        assert!(g.visible[0].row(8).cells.iter().all(is_blank));
        let ptr = match &g.visible[0] {
            LiveRow::Rich { row, .. } => row.cells.as_ptr(),
            _ => unreachable!(),
        };

        // The next default ASCII write from column 0 converts the blank rich
        // row to deferred ASCII while keeping its row buffer cached.
        g.write_ascii(0, 0, b"hello", Style::default());
        assert!(matches!(
            &g.visible[0],
            LiveRow::Ascii { bytes, expanded, .. }
                if bytes == b"hello"
                    && expanded.get().is_some_and(|row| row.cells.as_ptr() == ptr)
        ));
        assert_eq!(g.live(0).cells[0].ch, 'h');
        g.scroll(0, 2, 1, Style::default());
        assert_eq!(g.history_len(), 3);
        assert!(matches!(&g.history[2], Saved::Ascii { bytes, .. } if bytes == b"hello"));
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        assert!(matches!(g.visible[1], LiveRow::Ascii { .. }));

        // Rich writes reuse the existing rich row allocation.
        let ptr = match &g.visible[0] {
            LiveRow::Rich { row, .. } => row.cells.as_ptr(),
            _ => unreachable!(),
        };
        g.put(0, 0, 'Z', 1, colored);
        match &g.visible[0] {
            LiveRow::Rich { row, .. } => assert_eq!(row.cells.as_ptr(), ptr),
            _ => panic!("styled write must stay rich"),
        }
        assert_eq!(g.live(0).cells[0].ch, 'Z');
        assert_eq!(g.live(0).cells[0].style, colored);

        // Clearing a rich row to default blanks keeps it rich until a default
        // ASCII write converts it back to the deferred path.
        g.erase(0, 0, 8, Style::default());
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        assert!(g.live(0).cells.iter().all(is_blank));
        g.write_ascii(0, 0, b"plain", Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Ascii { bytes, .. } if bytes == b"plain"));
        assert_eq!(g.live(0).cells[0].ch, 'p');

        // Default reset of a rich row stays rich, while a styled reset keeps
        // the styled blank row rich.
        let mut g = Grid::new(4, 1, 2);
        g.put(0, 0, 'W', 1, colored);
        g.scroll(0, 1, 1, Style::default());
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        g.write_ascii(0, 0, b"hi", Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Ascii { bytes, .. } if bytes == b"hi"));
        g.put(0, 0, 'V', 1, colored);
        g.scroll(0, 1, 1, colored);
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        assert!(
            g.live(0)
                .cells
                .iter()
                .all(|cell| cell.style == colored && cell.width == 1)
        );

        let mut g = Grid::new(4, 1, 0);
        let _ = g.live_mut(0);
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        g.write_ascii(0, 0, b"hi", Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Ascii { bytes, .. } if bytes == b"hi"));
        expect_prefix(g.live(0), "hi");
    }

    #[test]
    fn row_stamps_are_unique_lazy_and_invalidated_by_writes() {
        let mut a = Grid::new(4, 3, 2);
        let b = Grid::new(4, 3, 2);
        assert!(a.visible[0].stamp_cell().get().is_none());
        let s0 = a.row_stamp(0).unwrap();
        let s1 = a.row_stamp(1).unwrap();
        let s2 = a.row_stamp(2).unwrap();
        assert_eq!(a.visible[0].stamp_cell().get(), Some(s0));
        assert_eq!(a.row_stamp(0), Some(s0));
        assert_ne!(s0, s1);
        assert_ne!(s1, s2);
        assert_ne!(s0, b.row_stamp(0).unwrap());

        let check_invalidates = |g: &mut Grid, y: usize, op: &mut dyn FnMut(&mut Grid)| {
            let before = g.row_stamp(y).unwrap();
            op(g);
            assert!(g.visible[y].stamp_cell().get().is_none());
            let after = g.row_stamp(y).unwrap();
            assert_ne!(before, after);
        };
        check_invalidates(&mut a, 0, &mut |g| g.put(0, 0, 'x', 1, Style::default()));
        check_invalidates(&mut a, 0, &mut |g| {
            g.write_ascii(0, 1, b"ab", Style::default())
        });
        check_invalidates(&mut a, 0, &mut |g| {
            g.write_wide(0, 0, &['界'], Style::default())
        });
        check_invalidates(&mut a, 0, &mut |g| g.erase(0, 0, 1, Style::default()));
        check_invalidates(&mut a, 0, &mut |g| g.insert(0, 0, 1, Style::default()));
        check_invalidates(&mut a, 0, &mut |g| g.delete(0, 0, 1, Style::default()));
        check_invalidates(&mut a, 0, &mut |g| g.mark_wrapped(0));
        check_invalidates(&mut a, 0, &mut |g| {
            g.live_mut(0).cells[0].ch = 'q';
        });

        let mut m = Grid::new(4, 2, 1);
        let before = m.row_stamp(0).unwrap();
        m.mark_wrapped(0);
        assert!(matches!(
            &m.visible[0],
            LiveRow::Ascii { bytes, wrapped: true, expanded, .. }
                if bytes.is_empty() && expanded.get().is_none()
        ));
        assert_ne!(m.row_stamp(0).unwrap(), before);
        assert!(m.live(0).wrapped);

        let mut g = Grid::new(4, 3, 2);
        let old: Vec<u64> = (0..3).map(|y| g.row_stamp(y).unwrap()).collect();
        g.scroll(0, 3, 1, Style::default());
        assert_eq!(g.row_stamp(0), Some(old[1]));
        assert_eq!(g.row_stamp(1), Some(old[2]));
        let blank_stamp = g.row_stamp(2).unwrap();
        assert!(!old.contains(&blank_stamp));
        g.scroll_view(1);
        assert_eq!(g.row_stamp(0), None);
        assert_eq!(g.row_stamp(1), Some(old[1]));
        assert_eq!(g.row_stamp(2), Some(old[2]));
        g.scroll_view(-1);

        let mut r = Grid::new(4, 3, 4);
        let old: Vec<u64> = (0..3).map(|y| r.row_stamp(y).unwrap()).collect();
        let _ = r.resize(5, 3, (0, 0));
        for y in 0..3 {
            let new = r.row_stamp(y).unwrap();
            assert!(!old.contains(&new), "resize must not reuse stamps");
        }
        let old2: Vec<u64> = (0..3).map(|y| r.row_stamp(y).unwrap()).collect();
        let _ = r.resize_fixed(3, 4, (0, 0));
        for y in 0..4 {
            let new = r.row_stamp(y).unwrap();
            assert!(!old2.contains(&new));
        }
    }

    #[test]
    fn clear_wrapped_updates_cached_row_only_when_wrapped() {
        let mut g = Grid::new(4, 2, 4);
        g.write_ascii(0, 0, b"ab", Style::default());
        g.mark_wrapped(0);
        assert!(g.live_is_deferred(0));
        let before = g.row_stamp(0).unwrap();
        g.clear_wrapped(0);
        assert!(!g.visible[0].wrapped());
        assert!(g.live_is_deferred(0));
        let after = g.row_stamp(0).unwrap();
        assert_ne!(before, after);
        g.clear_wrapped(0);
        assert_eq!(g.row_stamp(0), Some(after));

        let expanded = g.live(0) as *const Row;
        g.mark_wrapped(0);
        assert!(g.live(0).wrapped);
        g.clear_wrapped(0);
        assert!(!g.live(0).wrapped);
        assert!(std::ptr::eq(g.live(0), expanded));

        let mut rich = Grid::new(4, 1, 4);
        rich.put(0, 0, 'X', 1, colored());
        let stamp = rich.row_stamp(0).unwrap();
        rich.clear_wrapped(0);
        assert_eq!(rich.row_stamp(0), Some(stamp));
    }

    #[test]
    fn write_wide_batches_match_individual_puts() {
        let colored = colored();
        let mut batch = Grid::new(8, 2, 0);
        let mut single = Grid::new(8, 2, 0);
        for g in [&mut batch, &mut single] {
            g.put(0, 0, '甲', 2, Style::default());
            g.put(0, 2, '乙', 2, Style::default());
            g.put(0, 4, '丙', 2, Style::default());
            g.put(0, 6, '丁', 2, Style::default());
            g.live_mut(0).cells[2].extra.push('\u{301}');
            g.live_mut(0).cells[4].extra.push('\u{302}');
            g.write_ascii(1, 0, b"abcdef", Style::default());
        }
        let chars = ['界', '中', '文'];
        batch.write_wide(0, 1, &chars, colored);
        for (i, &ch) in chars.iter().enumerate() {
            single.put(0, 1 + i * 2, ch, 2, colored);
        }
        assert_eq!(batch.live(0), single.live(0));
        assert_eq!(batch.live(0).cells[0].ch, ' ');
        assert_eq!(batch.live(0).cells[0].style, colored);
        assert_eq!(batch.live(0).cells[0].width, 1);
        assert_eq!(batch.live(0).cells[1].ch, '界');
        assert_eq!(batch.live(0).cells[1].style, colored);
        assert!(batch.live(0).cells[1].extra.is_empty());
        assert_eq!(batch.live(0).cells[2].width, 0);
        assert_eq!(batch.live(0).cells[7].width, 1);
        assert_eq!(batch.live(0).cells[7].style, colored);

        assert!(matches!(batch.visible[1], LiveRow::Ascii { .. }));
        let chars = ['戊', '己'];
        batch.write_wide(1, 1, &chars, colored);
        for (i, &ch) in chars.iter().enumerate() {
            single.put(1, 1 + i * 2, ch, 2, colored);
        }
        assert_eq!(batch.live(1), single.live(1));
        assert!(matches!(batch.visible[1], LiveRow::Rich { .. }));
        assert_eq!(batch.live(1).cells[0].ch, 'a');
        assert_eq!(batch.live(1).cells[1].ch, '戊');
        assert_eq!(batch.live(1).cells[1].width, 2);
        assert_eq!(batch.live(1).cells[2].width, 0);
        assert_eq!(batch.live(1).cells[3].ch, '己');
        assert_eq!(batch.live(1).cells[4].width, 0);
        assert_eq!(batch.live(1).cells[5].ch, 'f');
    }

    #[test]
    fn full_ascii_history_swaps_buffers_with_recycled_row() {
        let mut g = Grid::new(8, 2, 1);
        g.write_ascii(0, 0, b"AB", Style::default());
        g.scroll(0, 2, 1, Style::default());
        assert!(matches!(&g.history[0], Saved::Ascii { bytes, .. } if bytes == b"AB"));
        g.write_ascii(0, 0, b"CD", Style::default());
        g.scroll(0, 2, 1, Style::default());
        assert!(matches!(&g.history[0], Saved::Ascii { bytes, .. } if bytes == b"CD"));
        assert!(matches!(
            &g.visible[1],
            LiveRow::Ascii { bytes, .. } if bytes.is_empty() && bytes.capacity() >= 2
        ));
    }

    #[test]
    fn dirty_end_bounds_rich_history_and_reset() {
        let colored = colored();
        let mut g = Grid::new(12, 2, 4);
        g.put(0, 2, 'X', 1, colored);
        match &g.visible[0] {
            LiveRow::Rich { dirty_end, .. } => assert_eq!(*dirty_end, 3),
            _ => panic!("styled put should be rich"),
        }
        assert_eq!(g.visible[0].used(), 3);

        // Shorter writes keep the max bound; wider writes extend it.
        g.put(0, 0, 'a', 1, colored);
        match &g.visible[0] {
            LiveRow::Rich { dirty_end, .. } => assert_eq!(*dirty_end, 3),
            _ => unreachable!(),
        }
        g.put(0, 5, '界', 2, colored);
        match &g.visible[0] {
            LiveRow::Rich { dirty_end, .. } => assert_eq!(*dirty_end, 7),
            _ => unreachable!(),
        }
        g.scroll(0, 2, 1, Style::default());
        match &g.history[0] {
            Saved::Rich { cells, .. } => assert_eq!(cells.len(), 7),
            _ => panic!("styled row should be rich"),
        }

        // Default reset clears only the dirty prefix and stays rich blank.
        assert!(matches!(g.visible[1], LiveRow::Rich { .. }));
        assert!(matches!(
            &g.visible[1],
            LiveRow::Rich { row, dirty_end: 0, .. } if row.cells.iter().all(is_blank)
        ));
        g.write_ascii(1, 0, b"ok", Style::default());
        assert!(matches!(&g.visible[1], LiveRow::Ascii { bytes, .. } if bytes == b"ok"));
        assert_eq!(g.live(1).cells[0].ch, 'o');

        // Non-default style reset fills the whole row and marks it full.
        let mut g = Grid::new(12, 2, 4);
        g.put(0, 1, 'Y', 1, colored);
        g.scroll(0, 2, 1, colored);
        match &g.visible[1] {
            LiveRow::Rich { row, dirty_end, .. } => {
                assert_eq!(*dirty_end, 12);
                assert!(
                    row.cells
                        .iter()
                        .all(|cell| cell.style == colored && cell.width == 1)
                );
            }
            _ => panic!("styled reset should stay rich"),
        }
        assert_eq!(g.visible[1].used(), 12);

        // ASCII -> Rich conversion includes existing bytes.len() in the bound.
        let mut g = Grid::new(12, 1, 0);
        g.write_ascii(0, 0, b"abcdef", Style::default());
        g.put(0, 1, 'Z', 1, colored);
        match &g.visible[0] {
            LiveRow::Rich { dirty_end, .. } => assert_eq!(*dirty_end, 6),
            _ => unreachable!(),
        }
        assert_eq!(g.visible[0].used(), 6);

        // live_mut is a full-row fallback.
        let _ = g.live_mut(0);
        match &g.visible[0] {
            LiveRow::Rich { dirty_end, .. } => assert_eq!(*dirty_end, 12),
            _ => unreachable!(),
        }
    }

    #[test]
    fn append_extra_keeps_row_bounds_content_and_stamps() {
        let colored = colored();
        let mut g = Grid::new(12, 2, 4);
        g.put(0, 5, '界', 2, colored);
        let before = g.row_stamp(0).unwrap();
        match &g.visible[0] {
            LiveRow::Rich { dirty_end, .. } => assert_eq!(*dirty_end, 7),
            _ => panic!("styled wide put should be rich"),
        }

        g.append_extra(0, 2, '\u{301}');
        match &g.visible[0] {
            LiveRow::Rich { row, dirty_end, .. } => {
                assert_eq!(*dirty_end, 7);
                assert_eq!(row.cells[2].extra, "\u{301}");
                assert_eq!(row.cells[5].ch, '界');
                assert_eq!(row.cells[5].width, 2);
                assert_eq!(row.cells[6].width, 0);
            }
            _ => unreachable!(),
        }
        assert_ne!(g.row_stamp(0).unwrap(), before);

        g.append_extra(0, 9, '\u{302}');
        match &g.visible[0] {
            LiveRow::Rich { row, dirty_end, .. } => {
                assert_eq!(*dirty_end, 10);
                assert_eq!(row.cells[9].extra, "\u{302}");
                assert_eq!(row.cells[5].ch, '界');
            }
            _ => unreachable!(),
        }

        let mut ascii = Grid::new(8, 1, 0);
        ascii.write_ascii(0, 0, b"hello", Style::default());
        let before = ascii.row_stamp(0).unwrap();
        ascii.append_extra(0, 1, '\u{301}');
        match &ascii.visible[0] {
            LiveRow::Rich { row, dirty_end, .. } => {
                assert_eq!(*dirty_end, 5);
                assert_eq!(row.cells[1].ch, 'e');
                assert_eq!(row.cells[1].extra, "\u{301}");
                assert_eq!(row.cells[4].ch, 'o');
            }
            _ => unreachable!(),
        }
        assert_ne!(ascii.row_stamp(0).unwrap(), before);

        let mut wide = Grid::new(16, 1, 0);
        wide.write_wide(0, 0, &['界'; 8], Style::default());
        let before = wide.row_stamp(0).unwrap();
        wide.append_extra(0, 2, '\u{301}');
        match &wide.visible[0] {
            LiveRow::Rich { row, dirty_end, .. } => {
                assert_eq!(*dirty_end, 16);
                assert_eq!(row.cells[0].ch, '界');
                assert_eq!(row.cells[1].width, 0);
                assert_eq!(row.cells[2].ch, '界');
                assert_eq!(row.cells[2].extra, "\u{301}");
                assert_eq!(row.cells[3].width, 0);
                assert_eq!(row.cells[14].ch, '界');
                assert_eq!(row.cells[15].width, 0);
            }
            _ => unreachable!(),
        }
        assert_ne!(wide.row_stamp(0).unwrap(), before);
    }

    #[test]
    fn dirty_end_wide_truncation_resize_and_complex_edits() {
        let colored = colored();
        let mut g = Grid::new(6, 2, 4);
        g.write_wide(0, 0, &['界', '中', '文'], colored);
        match &g.visible[0] {
            LiveRow::Rich { dirty_end, .. } => assert_eq!(*dirty_end, 6),
            _ => unreachable!(),
        }
        let _ = g.resize_fixed(4, 2, (0, 0));
        match &g.visible[0] {
            LiveRow::Rich { row, dirty_end, .. } => {
                assert_eq!(*dirty_end, 4);
                assert_eq!(row.cells[2].ch, '中');
                assert_eq!(row.cells[2].width, 2);
                assert_eq!(row.cells[3].width, 0);
            }
            _ => panic!("wide row should stay rich"),
        }
        let _ = g.resize_fixed(3, 2, (0, 0));
        match &g.visible[0] {
            LiveRow::Rich { row, dirty_end, .. } => {
                assert_eq!(*dirty_end, 3);
                assert_eq!(row.cells[0].ch, '界');
                assert_eq!(row.cells[1].width, 0);
                assert!(is_blank(&row.cells[2]));
            }
            _ => unreachable!(),
        }
        assert_eq!(g.visible[0].used(), 2);

        // History restored via resize gets the full-width fallback bound.
        let mut g = Grid::new(8, 1, 4);
        g.write_wide(0, 1, &['界'], colored);
        g.scroll(0, 1, 1, Style::default());
        assert_eq!(g.history_len(), 1);
        let ((_, _), _) = g.resize_fixed(8, 2, (0, 0));
        match &g.visible[0] {
            LiveRow::Rich { dirty_end, .. } => assert_eq!(*dirty_end, 8),
            _ => unreachable!(),
        }

        // erase / insert / delete use the full-row fallback.
        let mut g = Grid::new(8, 2, 4);
        g.put(0, 2, 'x', 1, colored);
        g.erase(0, 2, 3, Style::default());
        match &g.visible[0] {
            LiveRow::Rich { dirty_end, .. } => assert_eq!(*dirty_end, 8),
            _ => unreachable!(),
        }
        g.put(1, 0, 'y', 1, colored);
        g.insert(1, 0, 1, Style::default());
        match &g.visible[1] {
            LiveRow::Rich { dirty_end, .. } => assert_eq!(*dirty_end, 8),
            _ => unreachable!(),
        }
        g.delete(1, 0, 1, Style::default());
        match &g.visible[1] {
            LiveRow::Rich { dirty_end, .. } => assert_eq!(*dirty_end, 8),
            _ => unreachable!(),
        }

        // Whole-row erase shares reset_blank: default clears the bound,
        // styled fills the whole row and marks it full.
        g.erase(0, 0, 8, Style::default());
        match &g.visible[0] {
            LiveRow::Rich {
                row, dirty_end: 0, ..
            } => assert!(row.cells.iter().all(is_blank)),
            _ => unreachable!(),
        }
        g.erase(0, 0, 8, colored);
        match &g.visible[0] {
            LiveRow::Rich { row, dirty_end, .. } => {
                assert_eq!(*dirty_end, 8);
                assert!(
                    row.cells
                        .iter()
                        .all(|cell| cell.style == colored && cell.width == 1)
                );
            }
            _ => unreachable!(),
        }

        // Reflowed rich rows also carry the full-width fallback bound.
        let mut g = Grid::new(4, 2, 4);
        g.write_wide(0, 0, &['界', '中'], colored);
        g.mark_wrapped(0);
        let _ = g.resize(3, 2, (0, 0));
        match &g.visible[0] {
            LiveRow::Rich { dirty_end, .. } => assert_eq!(*dirty_end, 3),
            _ => unreachable!(),
        }
        assert_eq!(g.live(0).cells[0].ch, '界');
    }

    #[test]
    fn deferred_wide_rows_expand_history_and_stamps() {
        let mut g = Grid::new(16, 2, 4);
        let chars = ['中', '文', '日', '本', '語', '漢', '字', '東'];
        g.write_wide(0, 0, &chars, Style::default());
        match &g.visible[0] {
            LiveRow::Wide {
                chars: stored,
                wrapped: false,
                expanded,
                ..
            } => {
                assert_eq!(stored, &chars);
                assert!(expanded.get().is_none());
            }
            _ => panic!("long default wide write should stay deferred"),
        }
        assert_eq!(g.visible[0].used(), 16);
        let s0 = g.row_stamp(0).unwrap();
        g.mark_wrapped(0);
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars: stored, wrapped: true, expanded, .. }
                if stored == &chars && expanded.get().is_none()
        ));
        assert_ne!(g.row_stamp(0).unwrap(), s0);
        assert_eq!(g.live(0).cells.len(), 16);
        for (i, &ch) in chars.iter().enumerate() {
            let lead = &g.live(0).cells[i * 2];
            assert_eq!(lead.ch, ch);
            assert_eq!(lead.width, 2);
            assert_eq!(lead.style, Style::default());
            assert!(lead.extra.is_empty());
            assert!(!lead.explicit_space);
            let spacer = &g.live(0).cells[i * 2 + 1];
            assert_eq!(spacer.ch, ' ');
            assert_eq!(spacer.width, 0);
            assert_eq!(spacer.style, Style::default());
            assert!(spacer.extra.is_empty());
            assert!(!spacer.explicit_space);
        }
        assert!(matches!(g.visible[0], LiveRow::Wide { .. }));
        assert!(g.live(0).wrapped);

        g.scroll(0, 2, 1, Style::default());
        assert_eq!(g.history_len(), 1);
        match &g.history[0] {
            Saved::Wide {
                chars: stored,
                wrapped,
                ..
            } => {
                assert_eq!(stored, &chars);
                assert!(wrapped);
            }
            _ => panic!("wide row history should stay compact"),
        }
        assert!(matches!(
            &g.visible[1],
            LiveRow::Wide { chars: stored, wrapped: false, expanded, .. }
                if stored.is_empty() && expanded.get().is_none()
        ));
        g.scroll_view(1);
        let row = g.row(0);
        assert!(row.wrapped);
        assert_eq!(row.cells[0].ch, '中');
        assert_eq!(row.cells[0].width, 2);
        assert_eq!(row.cells[1].width, 0);
        assert_eq!(row.cells[14].ch, '東');
        assert_eq!(row.cells[15].width, 0);
        g.scroll_view(-1);

        // A default ASCII write at column 0 converts the blank wide row back
        // to the deferred ASCII path.
        g.write_ascii(1, 0, b"ok", Style::default());
        assert!(matches!(&g.visible[1], LiveRow::Ascii { bytes, .. } if bytes == b"ok"));
        assert_eq!(g.live(1).cells[0].ch, 'o');
        assert_eq!(g.live(1).cells[1].ch, 'k');
    }

    #[test]
    fn deferred_wide_history_reuses_char_buffers() {
        let mut g = Grid::new(16, 1, 1);
        let first = ['一', '二', '三', '四', '五', '六', '七', '八'];
        g.write_wide(0, 0, &first, Style::default());
        g.scroll(0, 1, 1, Style::default());
        match &g.history[0] {
            Saved::Wide {
                chars,
                wrapped: false,
                ..
            } => assert_eq!(chars, &first),
            _ => panic!("wide history expected"),
        }
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars, expanded, .. }
                if chars.is_empty() && expanded.get().is_none()
        ));
        let second = ['中', '文', '日', '本', '語', '漢', '字', '東'];
        g.write_wide(0, 0, &second, Style::default());
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars, expanded, .. }
                if chars == &second && expanded.get().is_none()
        ));
        g.scroll(0, 1, 1, Style::default());
        match &g.history[0] {
            Saved::Wide {
                chars,
                wrapped: false,
                ..
            } => assert_eq!(chars, &second),
            _ => panic!("wide history expected"),
        }
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars, .. } if chars.is_empty() && chars.capacity() >= second.len()
        ));

        // Non-default reset falls back to styled rich blanks; a later default
        // wide write preserves those trailing styled blanks.
        let colored = colored();
        let mut g = Grid::new(16, 1, 1);
        g.write_wide(0, 0, &first, Style::default());
        g.scroll(0, 1, 1, colored);
        match &g.history[0] {
            Saved::Wide { chars, .. } => assert_eq!(chars, &first),
            _ => panic!("wide history expected"),
        }
        match &g.visible[0] {
            LiveRow::Rich { row, dirty_end, .. } => {
                assert_eq!(*dirty_end, 16);
                assert!(
                    row.cells
                        .iter()
                        .all(|cell| cell.style == colored && cell.width == 1)
                );
            }
            _ => panic!("styled reset should be rich"),
        }
        g.write_wide(0, 0, &['日', '本'], Style::default());
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        let row = g.live(0);
        assert_eq!(row.cells[0].ch, '日');
        assert_eq!(row.cells[0].width, 2);
        assert_eq!(row.cells[0].style, Style::default());
        assert_eq!(row.cells[4].style, colored);
        assert_eq!(row.cells[4].width, 1);
        assert_eq!(row.cells[15].style, colored);
    }

    #[test]
    fn deferred_wide_falls_back_for_mixed_edits_and_resize() {
        let chars = ['一', '二', '三', '四', '五', '六', '七', '八'];
        let mut g = Grid::new(22, 2, 4);
        g.write_wide(0, 0, &chars, Style::default());
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars: stored, expanded, .. }
                if stored == &chars && expanded.get().is_none()
        ));
        let s0 = g.row_stamp(0).unwrap();
        g.put(0, 16, '新', 2, Style::default());
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars: stored, expanded, .. }
                if stored.len() == 9 && stored[8] == '新' && expanded.get().is_none()
        ));
        assert_ne!(g.row_stamp(0).unwrap(), s0);
        let s1 = g.row_stamp(0).unwrap();
        g.write_wide(0, 18, &['聞'], Style::default());
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars: stored, expanded, .. }
                if stored.len() == 10 && stored[9] == '聞' && expanded.get().is_none()
        ));
        assert_ne!(g.row_stamp(0).unwrap(), s1);
        let s2 = g.row_stamp(0).unwrap();
        g.write_ascii(0, 20, b"ab", Style::default());
        assert!(matches!(g.visible[0], LiveRow::Wide { .. }));
        assert_eq!(g.visible[0].used(), 22);
        assert_ne!(g.row_stamp(0).unwrap(), s2);
        let row = g.live(0);
        assert_eq!(row.cells[0].ch, '一');
        assert_eq!(row.cells[2].ch, '二');
        assert_eq!(row.cells[16].ch, '新');
        assert_eq!(row.cells[18].ch, '聞');
        assert_eq!(row.cells[20].ch, 'a');
        assert_eq!(row.cells[21].ch, 'b');

        // Blank ASCII rows defer from two wide glyphs; one stays rich.
        let mut g = Grid::new(20, 1, 4);
        g.write_wide(0, 0, &['中'], Style::default());
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        let mut g = Grid::new(20, 1, 4);
        let two = ['中', '文'];
        g.write_wide(0, 0, &two, Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Wide { used: 4, .. }));
        g.write_ascii(0, 4, b"ab", Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Wide { used: 6, .. }));
        let mut g = Grid::new(20, 1, 4);
        g.write_wide(0, 0, &chars, Style::default());
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars: stored, .. } if stored == &chars
        ));

        // Blank rich rows keep the larger threshold to switch to wide.
        let colored = colored();
        let seven = ['中'; 7];
        let mut g = Grid::new(20, 1, 4);
        g.put(0, 0, 'X', 1, colored);
        g.scroll(0, 1, 1, Style::default());
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        g.write_wide(0, 0, &seven, Style::default());
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        let mut g = Grid::new(20, 1, 4);
        g.put(0, 0, 'X', 1, colored);
        g.scroll(0, 1, 1, Style::default());
        g.write_wide(0, 0, &chars, Style::default());
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars: stored, .. } if stored == &chars
        ));

        // Partial overwrite and non-contiguous wide writes fall back to rich.
        let mut g = Grid::new(20, 2, 4);
        g.write_wide(0, 0, &chars, Style::default());
        g.put(0, 0, 'X', 1, Style::default());
        match &g.visible[0] {
            LiveRow::Rich { row, .. } => {
                assert_eq!(row.cells[0].ch, 'X');
                assert_eq!(row.cells[0].width, 1);
                assert!(is_blank(&row.cells[1]));
                assert_eq!(row.cells[2].ch, '二');
                assert_eq!(row.cells[2].width, 2);
                assert_eq!(row.cells[3].width, 0);
            }
            _ => panic!("partial overwrite should become rich"),
        }
        let mut g = Grid::new(20, 1, 4);
        g.write_wide(0, 0, &chars, Style::default());
        g.write_wide(0, 2, &['新'], Style::default());
        match &g.visible[0] {
            LiveRow::Rich { row, .. } => {
                assert_eq!(row.cells[0].ch, '一');
                assert_eq!(row.cells[2].ch, '新');
                assert_eq!(row.cells[2].width, 2);
                assert_eq!(row.cells[3].width, 0);
            }
            _ => panic!("non-append wide write should become rich"),
        }
        let mut g = Grid::new(8, 1, 4);
        g.write_ascii(0, 0, b"A ", Style::default());
        g.put(0, 2, '中', 2, Style::default());
        assert!(matches!(g.visible[0], LiveRow::Wide { .. }));
        assert_eq!(g.visible[0].used(), 4);
        assert_eq!(g.live(0).cells[0].ch, 'A');
        assert_eq!(g.live(0).cells[1].ch, ' ');
        assert!(g.live(0).cells[1].explicit_space);
        assert_eq!(g.live(0).cells[2].ch, '中');
        assert_eq!(g.live(0).cells[3].width, 0);

        // Fast width resize keeps wide rows deferred and truncates whole glyphs.
        let mut g = Grid::new(20, 1, 2);
        g.write_wide(0, 0, &chars, Style::default());
        let _ = g.resize(22, 1, (0, 0));
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars: stored, expanded, .. }
                if stored == &chars && expanded.get().is_none()
        ));
        let _ = g.resize_fixed(16, 1, (0, 0));
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars: stored, .. } if stored == &chars
        ));
        let _ = g.resize_fixed(15, 1, (0, 0));
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars: stored, .. } if stored.len() == 7
        ));
        assert_eq!(g.live(0).cells[0].ch, '一');
        assert_eq!(g.live(0).cells[12].ch, '七');
        assert_eq!(g.live(0).cells[13].width, 0);
        assert!(is_blank(&g.live(0).cells[14]));
        let _ = g.resize_fixed(14, 1, (0, 0));
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars: stored, .. } if stored.len() == 7
        ));

        // History restore keeps the deferred wide representation.
        let mut g = Grid::new(16, 1, 2);
        g.write_wide(0, 0, &chars, Style::default());
        g.scroll(0, 1, 1, Style::default());
        let ((_, _), _) = g.resize_fixed(16, 2, (0, 0));
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars: stored, .. } if stored == &chars
        ));
        assert_eq!(g.live(0).cells[0].ch, '一');
        assert_eq!(g.live(0).cells[14].ch, '八');

        // Reflow expands through the normal row semantics.
        let mut g = Grid::new(16, 2, 4);
        g.write_wide(0, 0, &chars, Style::default());
        g.mark_wrapped(0);
        let _ = g.resize(9, 2, (0, 0));
        assert_eq!(g.live(0).cells[0].ch, '一');
        assert_eq!(g.live(0).cells[0].width, 2);
        assert_eq!(g.live(0).cells[6].ch, '四');
        assert!(g.live(0).wrapped);
        assert_eq!(g.live(1).cells[0].ch, '五');
        assert_eq!(g.live(1).cells[0].width, 2);
        assert_eq!(g.live(1).cells[6].ch, '八');
        assert!(!g.live(1).wrapped);

        // Read-then-mutate combining marks reuse the expanded row and switch
        // to rich while preserving the wide cells.
        let mut g = Grid::new(16, 1, 0);
        g.write_wide(0, 0, &chars, Style::default());
        let _ = g.live(0);
        assert!(matches!(g.visible[0], LiveRow::Wide { .. }));
        g.live_mut(0).cells[0].extra.push('\u{301}');
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        let row = g.live(0);
        assert_eq!(row.cells[0].ch, '一');
        assert_eq!(&*row.cells[0].extra, "\u{301}");
        assert_eq!(row.cells[1].width, 0);
        assert_eq!(row.cells[2].ch, '二');
        assert_eq!(row.cells[3].width, 0);
    }

    #[test]
    fn compact_mixed_appends_ascii_wide_and_clips_without_splitting() {
        let mut g = Grid::new(12, 1, 4);
        g.write_ascii(0, 0, b"AB ", Style::default());
        g.write_wide(0, 3, &['中', '文'], Style::default());
        match &g.visible[0] {
            LiveRow::Wide {
                chars,
                used,
                expanded,
                ..
            } => {
                assert_eq!(chars, &['A', 'B', ' ', '中', '文']);
                assert_eq!(*used, 7);
                assert!(expanded.get().is_none());
            }
            _ => panic!("mixed row should be compact"),
        }
        assert_eq!(g.visible[0].used(), 7);
        let row = g.live(0);
        assert_eq!(row.cells[0].ch, 'A');
        assert_eq!(row.cells[1].ch, 'B');
        assert_eq!(row.cells[2].ch, ' ');
        assert!(row.cells[2].explicit_space);
        assert_eq!(row.cells[3].ch, '中');
        assert_eq!(row.cells[3].width, 2);
        assert_eq!(row.cells[4].width, 0);
        assert_eq!(row.cells[5].ch, '文');
        assert_eq!(row.cells[5].width, 2);
        assert_eq!(row.cells[6].width, 0);

        let before = g.row_stamp(0).unwrap();
        g.write_ascii(0, 7, b"C D", Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Wide { used: 10, .. }));
        assert_ne!(g.row_stamp(0).unwrap(), before);
        let row = g.live(0);
        assert_eq!(row.cells[7].ch, 'C');
        assert_eq!(row.cells[8].ch, ' ');
        assert!(row.cells[8].explicit_space);
        assert_eq!(row.cells[9].ch, 'D');

        let before = g.row_stamp(0).unwrap();
        g.put(0, 10, ' ', 1, Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Wide { used: 11, .. }));
        assert_ne!(g.row_stamp(0).unwrap(), before);
        let before = g.row_stamp(0).unwrap();
        g.put(0, 11, 'Z', 1, Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Wide { used: 12, .. }));
        assert_ne!(g.row_stamp(0).unwrap(), before);
        let row = g.live(0);
        assert_eq!(row.cells[10].ch, ' ');
        assert!(row.cells[10].explicit_space);
        assert_eq!(row.cells[11].ch, 'Z');

        g.scroll(0, 1, 1, Style::default());
        match &g.history[0] {
            Saved::Wide { chars, used, .. } => {
                assert_eq!(chars, &['A', 'B', ' ', '中', '文', 'C', ' ', 'D', ' ', 'Z']);
                assert_eq!(*used, 12);
            }
            _ => panic!("mixed history should stay compact"),
        }
        g.scroll_view(1);
        let row = g.row(0);
        assert_eq!(row.cells[2].ch, ' ');
        assert!(row.cells[2].explicit_space);
        assert_eq!(row.cells[8].ch, ' ');
        assert!(row.cells[8].explicit_space);
        assert_eq!(row.cells[10].ch, ' ');
        assert!(row.cells[10].explicit_space);
        g.scroll_view(-1);

        let mut g = Grid::new(10, 1, 4);
        g.write_ascii(0, 0, b"AB ", Style::default());
        g.write_wide(0, 3, &['中', '文', '字'], Style::default());
        assert_eq!(g.visible[0].used(), 9);
        let _ = g.resize_fixed(6, 1, (0, 0));
        match &g.visible[0] {
            LiveRow::Wide { chars, used, .. } => {
                assert_eq!(chars, &['A', 'B', ' ', '中']);
                assert_eq!(*used, 5);
            }
            _ => unreachable!(),
        }
        let row = g.live(0);
        assert_eq!(row.cells[3].ch, '中');
        assert_eq!(row.cells[3].width, 2);
        assert!(is_blank(&row.cells[5]));
        let _ = g.resize_fixed(4, 1, (0, 0));
        match &g.visible[0] {
            LiveRow::Wide { chars, used, .. } => {
                assert_eq!(chars, &['A', 'B', ' ']);
                assert_eq!(*used, 3);
            }
            _ => unreachable!(),
        }
        assert!(is_blank(&g.live(0).cells[3]));

        let mut g = Grid::new(8, 1, 0);
        g.write_ascii(0, 2, b"A", Style::default());
        g.write_wide(0, 3, &['中'], Style::default());
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        let row = g.live(0);
        assert!(is_blank(&row.cells[0]));
        assert!(is_blank(&row.cells[1]));
        assert_eq!(row.cells[2].ch, 'A');
        assert_eq!(row.cells[3].ch, '中');
        assert_eq!(row.cells[3].width, 2);
        let mut g = Grid::new(4, 1, 0);
        g.put(0, 0, 'A', 2, Style::default());
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        assert_eq!(g.live(0).cells[0].width, 2);
        assert_eq!(g.live(0).cells[1].width, 0);
        let mut g = Grid::new(4, 1, 0);
        g.put(0, 0, '中', 1, Style::default());
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        assert_eq!(g.live(0).cells[0].ch, '中');
        assert_eq!(g.live(0).cells[0].width, 1);
    }

    #[test]
    fn compact_mixed_reuses_vec_and_restores_ascii_compression() {
        let mut g = Grid::new(8, 1, 1);
        g.write_ascii(0, 0, b"ab", Style::default());
        g.write_wide(0, 2, &['中'], Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Wide { used: 4, .. }));
        g.scroll(0, 1, 1, Style::default());
        assert!(matches!(&g.history[0], Saved::Wide { used: 4, .. }));

        g.write_ascii(0, 0, b"cd", Style::default());
        g.write_wide(0, 2, &['文'], Style::default());
        g.scroll(0, 1, 1, Style::default());
        match &g.history[0] {
            Saved::Wide { chars, used, .. } => {
                assert_eq!(chars, &['c', 'd', '文']);
                assert_eq!(*used, 4);
            }
            _ => panic!("mixed history expected"),
        }
        let ptr = match &g.visible[0] {
            LiveRow::Wide { chars, used, .. } => {
                assert!(chars.is_empty());
                assert_eq!(*used, 0);
                assert!(chars.capacity() >= 3);
                chars.as_ptr()
            }
            _ => panic!("mixed row should stay compact blank"),
        };

        g.write_ascii(0, 0, b"ef", Style::default());
        g.write_wide(0, 2, &['日'], Style::default());
        match &g.visible[0] {
            LiveRow::Wide { chars, used, .. } => {
                assert_eq!(chars, &['e', 'f', '日']);
                assert_eq!(*used, 4);
                assert_eq!(chars.as_ptr(), ptr);
            }
            _ => panic!("mixed row should stay compact"),
        }
        g.scroll(0, 1, 1, Style::default());
        assert!(matches!(&g.history[0], Saved::Wide { used: 4, .. }));

        assert!(matches!(&g.visible[0], LiveRow::Wide { chars, .. } if chars.is_empty()));
        g.write_ascii(0, 0, b"plain", Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Wide { used: 5, .. }));
        g.scroll(0, 1, 1, Style::default());
        assert!(matches!(&g.history[0], Saved::Ascii { bytes, .. } if bytes == b"plain"));
        assert!(matches!(&g.visible[0], LiveRow::Ascii { bytes, .. } if bytes.is_empty()));
        g.write_ascii(0, 0, b"next", Style::default());
        assert!(matches!(&g.visible[0], LiveRow::Ascii { bytes, .. } if bytes == b"next"));
        g.scroll(0, 1, 1, Style::default());
        assert!(matches!(&g.history[0], Saved::Ascii { bytes, .. } if bytes == b"next"));
        assert!(matches!(&g.visible[0], LiveRow::Ascii { bytes, .. } if bytes.is_empty()));
    }

    #[test]
    fn previous_glyph_reads_deferred_tail_and_ascii_without_expanding() {
        let mut g = Grid::new(12, 1, 0);
        assert_eq!(g.previous_glyph(0, 0), None);
        g.write_ascii(0, 0, b"AB", Style::default());
        g.write_wide(0, 2, &['中', '文'], Style::default());
        assert!(matches!(g.visible[0], LiveRow::Wide { used: 6, .. }));
        assert_eq!(g.previous_glyph(0, 6), Some((4, '文', Extra::default())));
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { expanded, .. } if expanded.get().is_none()
        ));
        g.put(0, 6, '😀', 2, Style::default());
        assert_eq!(g.previous_glyph(0, 8), Some((6, '😀', Extra::default())));
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { expanded, .. } if expanded.get().is_none()
        ));
        g.write_ascii(0, 8, b"z", Style::default());
        assert_eq!(g.previous_glyph(0, 9), Some((8, 'z', Extra::default())));
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { expanded, .. } if expanded.get().is_none()
        ));
        assert_eq!(g.previous_glyph(0, 5), Some((4, '文', Extra::default())));
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { expanded, .. } if expanded.get().is_some()
        ));

        let mut g = Grid::new(6, 1, 0);
        g.write_ascii(0, 2, b"b", Style::default());
        assert!(matches!(
            &g.visible[0],
            LiveRow::Ascii { expanded, .. } if expanded.get().is_none()
        ));
        assert_eq!(g.previous_glyph(0, 0), None);
        assert_eq!(g.previous_glyph(0, 1), Some((0, ' ', Extra::default())));
        assert_eq!(g.previous_glyph(0, 2), Some((1, ' ', Extra::default())));
        assert_eq!(g.previous_glyph(0, 3), Some((2, 'b', Extra::default())));
        assert_eq!(g.previous_glyph(0, 5), Some((4, ' ', Extra::default())));
        assert_eq!(g.previous_glyph(0, 99), Some((5, ' ', Extra::default())));
        assert!(matches!(
            &g.visible[0],
            LiveRow::Ascii { expanded, .. } if expanded.get().is_none()
        ));

        let colored = colored();
        let mut g = Grid::new(8, 1, 0);
        g.put(0, 0, '界', 2, colored);
        g.append_extra(0, 0, '\u{301}');
        let mut extra = Extra::default();
        extra.push('\u{301}');
        assert_eq!(g.previous_glyph(0, 2), Some((0, '界', extra)));
        assert_eq!(g.previous_glyph(0, 1), Some((0, '界', extra)));
    }

    #[test]
    fn history_spares_reuse_buffers_across_interleaved_kinds() {
        let colored = colored();
        let mut g = Grid::new(16, 1, 2);

        g.put(0, 0, 'X', 1, colored);
        g.scroll(0, 1, 1, Style::default());
        let r1 = match &g.history[0] {
            Saved::Rich { cells, .. } => cells.as_ptr(),
            _ => panic!("rich history expected"),
        };

        g.put(0, 0, 'Y', 1, colored);
        g.scroll(0, 1, 1, Style::default());
        let r2 = match &g.history[1] {
            Saved::Rich { cells, .. } => cells.as_ptr(),
            _ => panic!("rich history expected"),
        };

        g.write_wide(0, 0, &['中'; 8], Style::default());
        g.scroll(0, 1, 1, Style::default());
        match &g.visible[0] {
            LiveRow::Wide { chars, used, .. } => {
                assert!(chars.is_empty());
                assert_eq!(*used, 0);
            }
            _ => panic!("wide blank row expected"),
        }
        assert!(matches!(
            &g.history_spare,
            Some(Saved::Rich { cells, .. }) if cells.as_ptr() == r1
        ));

        g.put(0, 0, 'a', 1, Style::default());
        g.scroll(0, 1, 1, Style::default());
        assert!(matches!(
            &g.history[1],
            Saved::Rich { cells, .. } if cells.as_ptr() == r2
        ));

        g.put(0, 0, 'b', 1, Style::default());
        g.scroll(0, 1, 1, Style::default());
        assert!(matches!(
            &g.history[1],
            Saved::Rich { cells, .. } if cells.as_ptr() == r1
        ));
        let w1 = match &g.history_spare {
            Some(Saved::Wide { chars, .. }) => chars.as_ptr(),
            _ => panic!("wide spare expected"),
        };

        g.write_wide(0, 0, &['一'; 8], Style::default());
        g.mark_wrapped(0);
        g.scroll(0, 1, 1, Style::default());
        assert!(g.history[1].wrapped());
        assert!(matches!(
            &g.visible[0],
            LiveRow::Wide { chars, used, .. }
                if chars.is_empty() && *used == 0 && chars.as_ptr() == w1
        ));
    }

    #[test]
    fn history_spares_respect_capacity_limit_and_clear() {
        let max_cells = HISTORY_SPARE_MAX_BYTES / std::mem::size_of::<Cell>();
        for (cols, kept) in [(max_cells, true), (max_cells + 1, false)] {
            let mut g = Grid::new(cols, 1, 1);
            g.put(0, cols - 1, 'X', 1, colored());
            g.scroll(0, 1, 1, Style::default());
            g.write_wide(0, 0, &['中'; 8], Style::default());
            g.scroll(0, 1, 1, Style::default());
            assert_eq!(g.history_spare.is_some(), kept, "cols {cols}");
            assert!(matches!(g.history[0], Saved::Wide { .. }));
        }

        let mut g = Grid::new(16, 1, 1);
        g.write_wide(0, 0, &['中'; 8], Style::default());
        g.scroll(0, 1, 1, Style::default());
        g.put(0, 0, 'X', 1, colored());
        g.scroll(0, 1, 1, Style::default());
        assert!(g.history_spare.is_some());
        g.clear_history();
        assert!(g.history.is_empty());
        assert!(g.history_spare.is_none());
    }

    fn runs_of(runs: &Option<Box<StyleRuns>>) -> Vec<(usize, Style)> {
        runs.as_deref().map_or_else(Vec::new, |runs| {
            runs.as_slice()
                .iter()
                .map(|run| (run.end, run.style))
                .collect()
        })
    }

    fn live_ascii(g: &Grid) -> (&[u8], &Option<Box<StyleRuns>>) {
        match &g.visible[0] {
            LiveRow::Ascii { bytes, runs, .. } => (bytes, runs),
            _ => panic!("live ASCII row expected"),
        }
    }

    fn saved_ascii(saved: &Saved) -> (&[u8], &Option<Box<StyleRuns>>, bool) {
        match saved {
            Saved::Ascii {
                bytes,
                runs,
                wrapped,
                ..
            } => (bytes, runs, *wrapped),
            _ => panic!("saved ASCII row expected"),
        }
    }

    fn scroll_history(g: &mut Grid) {
        g.scroll(0, g.rows, 1, Style::default());
    }

    fn scroll_rich(g: &mut Grid) {
        scroll_history(g);
        assert!(matches!(&g.history[0], Saved::Rich { .. }));
    }

    #[test]
    fn styled_ascii_write_appends_runs_and_reuses_history_buffers() {
        let colored = colored();
        let mut g = Grid::new(12, 2, 4);
        g.write_ascii(0, 0, b"AB CD", colored);
        let (bytes, runs) = live_ascii(&g);
        assert_eq!(bytes, b"AB CD");
        assert_eq!(runs_of(runs), vec![(5, colored)]);
        assert!(matches!(
            &g.visible[0],
            LiveRow::Ascii { expanded, .. } if expanded.get().is_none()
        ));
        g.write_ascii(0, 5, b" tail", Style::default());
        g.write_ascii(0, 10, b"XY", colored);
        let (bytes, runs) = live_ascii(&g);
        assert_eq!(bytes, b"AB CD tailXY");
        assert_eq!(
            runs_of(runs),
            vec![(5, colored), (10, Style::default()), (12, colored)]
        );
        let row = g.live(0);
        for (i, &byte) in b"AB CD tailXY".iter().enumerate() {
            let cell = &row.cells[i];
            assert_eq!(cell.ch, byte as char);
            assert_eq!(cell.explicit_space, byte == b' ');
            let expected = if !(5..10).contains(&i) {
                colored
            } else {
                Style::default()
            };
            assert_eq!(cell.style, expected, "column {i}");
        }
        scroll_history(&mut g);
        let (bytes, runs, wrapped) = saved_ascii(&g.history[0]);
        assert!(!wrapped);
        assert_eq!(bytes, b"AB CD tailXY");
        assert_eq!(
            runs_of(runs),
            vec![(5, colored), (10, Style::default()), (12, colored)]
        );
        assert!(g.history[0].capacity_bytes() * 2 < 12 * std::mem::size_of::<Cell>());
        assert_eq!(g.history[0].fit_width(), Some(12));
        assert_eq!(g.history[0].first_width(), 1);
        g.scroll_view(1);
        let row = g.row(0);
        assert_eq!(
            (row.cells[0].style, row.cells[5].style, row.cells[10].style),
            (colored, Style::default(), colored)
        );
        assert!(row.cells[5].explicit_space);
        g.scroll_view(-1);

        let mut g = Grid::new(12, 1, 1);
        g.write_ascii(0, 0, b"ABCDEFGHIJKL", colored);
        scroll_history(&mut g);
        assert!(matches!(&g.history[0], Saved::Ascii { runs: Some(_), .. }));
        g.write_ascii(0, 0, b"MNOPQRSTUVWX", colored);
        scroll_history(&mut g);
        let (bytes, runs) = live_ascii(&g);
        let (bp, rp) = (
            bytes.as_ptr(),
            runs.as_deref().expect("reusable runs") as *const StyleRuns,
        );
        g.write_ascii(0, 0, b"YZABCDEFGHIJ", colored);
        let (bytes, runs) = live_ascii(&g);
        assert_eq!(
            (bytes.as_ptr(), runs.as_deref().unwrap() as *const StyleRuns),
            (bp, rp)
        );
        assert_eq!(bytes, b"YZABCDEFGHIJ");
        assert_eq!(runs_of(runs), vec![(12, colored)]);
        scroll_history(&mut g);
        let (bytes, runs, _) = saved_ascii(&g.history[0]);
        assert_eq!(
            (bytes.as_ptr(), runs.as_deref().unwrap() as *const StyleRuns),
            (bp, rp)
        );
        assert_eq!(bytes, b"YZABCDEFGHIJ");
    }

    #[test]
    fn styled_ascii_overwrites_holes_wide_and_combining_fallback() {
        let colored = colored();
        let mut g = Grid::new(12, 1, 2);
        g.write_ascii(0, 0, b"AB CD", colored);
        g.write_ascii(0, 1, b"XYZ", Style::default());
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        let row = g.live(0);
        assert_eq!(row.cells[0].style, colored);
        assert_eq!(row.cells[1].ch, 'X');
        assert_eq!(row.cells[3].ch, 'Z');
        assert_eq!(row.cells[4].style, colored);
        scroll_rich(&mut g);
        assert_eq!(g.history[0].decode(12).cells[4].style, colored);

        let mut g = Grid::new(12, 1, 2);
        g.write_ascii(0, 2, b"A", Style::default());
        g.write_ascii(0, 3, b"BC", colored);
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        assert!(is_blank(&g.live(0).cells[0]) && is_blank(&g.live(0).cells[1]));
        assert_eq!(g.live(0).cells[3].style, colored);
        scroll_rich(&mut g);

        let mut g = Grid::new(12, 1, 2);
        g.write_ascii(0, 0, b"AB CD", colored);
        g.write_wide(0, 5, &['中'], Style::default());
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        let row = g.live(0);
        assert!(row.cells[2].explicit_space);
        assert_eq!(
            (row.cells[0].style, row.cells[5].ch, row.cells[5].width),
            (colored, '中', 2)
        );
        scroll_rich(&mut g);

        let mut g = Grid::new(12, 1, 2);
        g.write_ascii(0, 0, b"AB CD", colored);
        g.append_extra(0, 0, '\u{301}');
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        assert_eq!(&*g.live(0).cells[0].extra, "\u{301}");
        scroll_rich(&mut g);
        assert_eq!(&*g.history[0].decode(12).cells[0].extra, "\u{301}");

        let mut g = Grid::new(12, 1, 2);
        g.write_ascii(0, 0, b"AB CD", colored);
        g.erase(0, 1, 3, Style::default());
        assert!(matches!(g.visible[0], LiveRow::Rich { .. }));
        assert!(is_blank(&g.live(0).cells[1]) && is_blank(&g.live(0).cells[2]));
        assert_eq!(g.live(0).cells[4].style, colored);
        scroll_rich(&mut g);
    }

    #[test]
    fn styled_ascii_default_switch_full_width_clip_reflow_and_spares() {
        let colored = colored();
        let other = Style {
            fg: Color::Indexed(4),
            flags: StyleFlags::BOLD,
            ..Style::default()
        };

        let mut g = Grid::new(12, 1, 2);
        g.write_ascii(0, 0, b"AB CD EF GHI", colored);
        g.write_ascii(0, 0, b"0123456789AB", Style::default());
        let (bytes, runs) = live_ascii(&g);
        assert_eq!(bytes, b"0123456789AB");
        assert!(!has_style_runs(runs));
        scroll_history(&mut g);
        let (bytes, runs, _) = saved_ascii(&g.history[0]);
        assert_eq!(bytes, b"0123456789AB");
        assert!(runs.is_none());
        assert_eq!(g.history[0].decode(12).cells[0].style, Style::default());

        let mut g = Grid::new(12, 1, 2);
        g.write_ascii(0, 0, b"ABCDEFGHIJKL", colored);
        g.write_ascii(0, 0, b"abcdefghijkl", other);
        let (bytes, runs) = live_ascii(&g);
        assert_eq!(bytes, b"abcdefghijkl");
        assert_eq!(runs_of(runs), vec![(12, other)]);
        assert!(g.live(0).cells.iter().all(|cell| cell.style == other));
        scroll_history(&mut g);
        assert!(matches!(
            &g.history[0],
            Saved::Ascii { bytes, runs: Some(_), .. } if bytes == b"abcdefghijkl"
        ));

        let mut g = Grid::new(12, 1, 4);
        g.write_ascii(0, 0, b"ABCDEFGHIJKL", colored);
        scroll_history(&mut g);
        let _ = g.resize_fixed(5, 1, (0, 0));
        let (bytes, runs, _) = saved_ascii(&g.history[0]);
        assert_eq!(bytes, b"ABCDE");
        assert_eq!(runs_of(runs), vec![(5, colored)]);
        let row = g.history[0].decode(12);
        assert_eq!((row.cells[4].ch, row.cells[4].style), ('E', colored));
        assert!(is_blank(&row.cells[5]));
        let _ = g.resize_fixed(16, 1, (0, 0));
        assert!(matches!(
            &g.history[0],
            Saved::Ascii { bytes, .. } if bytes == b"ABCDE"
        ));

        let mut wrapped = Grid::new(12, 1, 2);
        wrapped.write_ascii(0, 0, b"ABCDEFGH", colored);
        wrapped.mark_wrapped(0);
        scroll_history(&mut wrapped);
        assert!(matches!(
            &wrapped.history[0],
            Saved::Ascii { wrapped: true, .. }
        ));
        assert_eq!(
            (
                wrapped.history[0].fit_width(),
                wrapped.history[0].first_width()
            ),
            (None, 1)
        );
        let row = wrapped.history[0].decode(12);
        assert!(row.wrapped && row.cells[0].style == colored && row.cells[7].ch == 'H');

        let mut reflow = Grid::new(10, 2, 4);
        for (x, bytes, style) in [
            (0, b"AB".as_slice(), colored),
            (2, b"CD".as_slice(), other),
            (4, b"EF".as_slice(), colored),
            (6, b"GH".as_slice(), other),
            (8, b"IJ".as_slice(), colored),
        ] {
            reflow.write_ascii(0, x, bytes, style);
        }
        assert_eq!(runs_of(live_ascii(&reflow).1).len(), 5);
        scroll_history(&mut reflow);
        let _ = reflow.resize(5, 4, (0, 0));
        for (y, styles) in [
            [colored, colored, other, other, colored],
            [colored, other, other, colored, colored],
        ]
        .iter()
        .enumerate()
        {
            let row = reflow.row(y);
            for (x, &style) in styles.iter().enumerate() {
                assert_eq!(row.cells[x].style, style, "row {y} col {x}");
            }
            assert_eq!(row.wrapped, y == 0);
        }
        assert_eq!(
            (reflow.row(0).cells[0].ch, reflow.row(1).cells[4].ch),
            ('A', 'J')
        );

        let mut g = Grid::new(80, 1, 1);
        g.write_ascii(0, 0, &[b'X'; 80], colored);
        scroll_history(&mut g);
        assert!(matches!(&g.history[0], Saved::Ascii { runs: Some(_), .. }));
        assert!(g.history[0].capacity_bytes() * 8 < 80 * std::mem::size_of::<Cell>());
        g.write_wide(0, 0, &['中'; 8], Style::default());
        scroll_history(&mut g);
        assert!(matches!(
            &g.history_spare,
            Some(Saved::Ascii { runs: Some(_), .. })
        ));
        g.clear_history();
        assert!(g.history.is_empty() && g.history_spare.is_none());

        let run_cap = HISTORY_SPARE_MAX_BYTES / std::mem::size_of::<StyleRun>() + 1;
        let mut g = Grid::new(16, 1, 1);
        g.history.push_back(Saved::Ascii {
            bytes: Vec::new(),
            runs: Some(Box::new(StyleRuns(Vec::with_capacity(run_cap)))),
            wrapped: false,
        });
        g.write_wide(0, 0, &['中'; 8], Style::default());
        scroll_history(&mut g);
        assert!(g.history_spare.is_none());
        assert!(matches!(&g.history[0], Saved::Wide { .. }));
    }
}
