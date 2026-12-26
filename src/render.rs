//! Cairo/Pango terminal renderer with per-row incremental repainting.
//!
//! The renderer owns a persistent RGB24 image surface, a Pango layout, cursor
//! animation state, and snapshots of the visible rows. Unchanged frames do no
//! drawing; changed rows are repainted from a clean background, and overlays
//! (cursor, IME preedit, cursor trail) invalidate the rows they touch.

use std::error::Error;
use std::io;
use std::ops::Range;
use std::time::Instant;

use pangocairo::cairo::{Antialias, Context, Format, ImageSurface, Operator};
use pangocairo::pango::{self, prelude::*};

use crate::config::CursorConfig;
use crate::cursor::{Cursor, Frame};
use crate::graphics::{Layer, VirtualLayout};
use crate::model::{Cell, Color, Colors, CursorShape, Extra, Style, StyleFlags, WindowSize};
use crate::palette;
use crate::terminal::Terminal;

mod layouts;
mod symbols;

/// Pango layout flags that keep terminal text unligatured and single-line.
const FONT_FEATURES: &str = "liga=0,clig=0,calt=0,kern=0";
/// Kitty graphics placeholder cell.
const PLACEHOLDER: char = '\u{10eeee}';

/// Grid placement inside the physical-pixel surface.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Viewport {
    origin: (u32, u32),
    cols: usize,
    rows: usize,
}

/// Compact snapshot of one cell's visual state.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CellSnapshot {
    ch: char,
    width: u8,
    selected: bool,
    style: Style,
    extra: Extra,
}

impl CellSnapshot {
    fn new(term: &Terminal, cells: &[Cell], x: usize, y: usize) -> Self {
        let cell = &cells[x];
        Self {
            ch: cell.ch,
            width: cell.width,
            selected: is_selected(term, cells, x, y),
            style: cell.style,
            extra: cell.extra,
        }
    }

    fn has_blink(self) -> bool {
        self.width != 0
            && self.ch != PLACEHOLDER
            && !self.style.flags.contains(StyleFlags::HIDDEN)
            && self.style.flags.contains(StyleFlags::BLINK)
    }
}

/// Reusable snapshot of one visible row.
#[derive(Default)]
struct RowSnapshot {
    cells: Vec<CellSnapshot>,
    has_blink: bool,
    stamp: Option<u64>,
}

impl RowSnapshot {
    /// Update in place and return `(same, old_has_blink, new_has_blink)`.
    fn update(
        &mut self,
        term: &Terminal,
        cells: &[Cell],
        cols: usize,
        y: usize,
    ) -> (bool, bool, bool) {
        let old_len = self.cells.len();
        let mut same = old_len == cols;
        let mut has_blink = false;
        for x in 0..cols {
            let snapshot = CellSnapshot::new(term, cells, x, y);
            has_blink |= snapshot.has_blink();
            if x < old_len {
                if self.cells[x] != snapshot {
                    same = false;
                    self.cells[x] = snapshot;
                }
            } else {
                same = false;
                self.cells.push(snapshot);
            }
        }
        if old_len > cols {
            self.cells.truncate(cols);
            same = false;
        }
        let old_has_blink = self.has_blink;
        self.has_blink = has_blink;
        (same, old_has_blink, has_blink)
    }
}

/// Pango state shared by cached text runs and the uncached IME preedit layout.
struct Text {
    layout: pango::Layout,
    fonts: [pango::FontDescription; 4],
    layouts: layouts::Layouts,
    baseline: f64,
}

impl Text {
    fn draw_run(
        &mut self,
        cr: &Context,
        text: &str,
        left: f64,
        top: f64,
        target_width: f64,
        variant: usize,
    ) -> Result<(), Box<dyn Error>> {
        if text.is_empty() || target_width <= 0.0 {
            return Ok(());
        }
        let (layout, line, measured, _, layout_baseline) =
            self.layouts
                .get_line(&self.layout, &self.fonts, variant, text);
        let paint = match line {
            Some(line) => LayoutPaint::Line {
                line,
                baseline: layout_baseline,
            },
            None => LayoutPaint::Layout(layout),
        };
        let y = top + self.baseline - layout_baseline;
        show_layout_at(cr, paint, y, left, target_width, measured)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_glyph(
        &mut self,
        cr: &Context,
        text: &str,
        left: f64,
        top: f64,
        cell_width: f64,
        max_width: f64,
        cell_height: f64,
        variant: usize,
    ) -> Result<(), Box<dyn Error>> {
        if text.is_empty() || cell_width <= 0.0 || max_width <= 0.0 || cell_height <= 0.0 {
            return Ok(());
        }
        let (layout, line, measured, measured_height, layout_baseline) =
            self.layouts
                .get_line(&self.layout, &self.fonts, variant, text);
        if measured <= 0 {
            return Ok(());
        }
        let paint = match line {
            Some(line) => LayoutPaint::Line {
                line,
                baseline: layout_baseline,
            },
            None => LayoutPaint::Layout(layout),
        };
        let measured_f = f64::from(measured);
        let layout_h = f64::from(measured_height.max(1));
        if measured_f <= cell_width && layout_h <= cell_height {
            let y = top + self.baseline - layout_baseline;
            return show_layout_unscaled(cr, paint, y, left);
        }
        let slot_width = if measured_f > cell_width {
            max_width.max(cell_width)
        } else {
            cell_width
        };
        let scale = (slot_width / measured_f)
            .min(cell_height / layout_h)
            .min(1.0);
        if 1.0 - scale <= 0.001 {
            let y = top + self.baseline - layout_baseline;
            return show_layout_unscaled(cr, paint, y, left);
        }
        let scaled_w = measured_f * scale;
        let scaled_h = layout_h * scale;
        let offset_x = left + (slot_width - scaled_w) / 2.0;
        let offset_y = top + (cell_height - scaled_h) / 2.0;
        show_layout_uniform(
            cr,
            paint,
            (left, top, slot_width, cell_height),
            (offset_x, offset_y),
            scale,
        )
    }
}

/// Geometry of the cursor head in absolute physical pixels.
#[derive(Clone, Copy)]
struct CursorGeometry {
    col: usize,
    row: usize,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

/// A persistent Cairo/Pango renderer for one terminal window.
pub struct Renderer {
    surface: ImageSurface,
    cr: Context,
    surface_size: (u32, u32),

    text: Text,
    text_buf: String,
    powerline_tiles: symbols::PowerlineTiles,

    cell_width: f64,
    cell_height: f64,
    line: f64,
    gap: f64,
    cursor_size: f64,
    scale: f64,

    cursor: Cursor,
    cursor_opts: CursorConfig,
    frame: Option<Frame>,
    damage: Vec<Range<u32>>,
    dirty_rows: Vec<usize>,
    row_snapshots: Vec<RowSnapshot>,
    scroll_reuse: Option<usize>,

    last_preedit: String,
    last_preedit_anchor: Option<(usize, usize)>,
    last_cursor: Option<(CursorShape, usize, usize)>,
    last_blink_on: bool,
    has_blink: bool,
    blink_on: bool,
    force_full: bool,

    last_origin: Option<(u32, u32)>,
    last_term_size: Option<WindowSize>,
    last_selection_bounds: Option<(usize, usize, usize, usize)>,
    last_url_revision: Option<u64>,
    last_colors: Colors,
    last_reverse: bool,
    last_accent: u32,
    last_graphics: Option<(u64, usize)>,
    virtual_layout: VirtualLayout,
    had_trail: bool,
}

impl Renderer {
    /// Create a renderer for a Pango font description at `scale` device pixels
    /// per logical pixel.
    pub fn new(font: &str, scale: f64) -> Result<Self, Box<dyn Error>> {
        if !scale.is_finite() || scale <= 0.0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "scale must be finite and positive",
            )
            .into());
        }

        let surface = ImageSurface::create(Format::Rgb24, 1, 1)?;
        let cr = Context::new(&surface)?;

        let font_map = pangocairo::FontMap::default();
        let context = font_map.create_context();
        pangocairo::functions::context_set_resolution(&context, 96.0 * scale);

        let layout = pango::Layout::new(&context);
        layout.set_single_paragraph_mode(true);
        layout.set_auto_dir(false);

        let attrs = pango::AttrList::new();
        attrs.insert(pango::AttrFontFeatures::new(FONT_FEATURES));
        layout.set_attributes(Some(&attrs));

        let mut base = pango::FontDescription::from_string(font);
        let size = if base.size() <= 0 {
            12 * pango::SCALE
        } else {
            base.size()
        };
        base.set_size(size.clamp(5 * pango::SCALE, 72 * pango::SCALE));
        let base_weight = base.weight();
        let base_style = base.style();

        let fonts = std::array::from_fn(|variant| {
            let mut desc = base.clone();
            desc.set_weight(if variant & 1 != 0 {
                pango::Weight::Bold
            } else {
                base_weight
            });
            desc.set_style(if variant & 2 != 0 {
                pango::Style::Italic
            } else {
                base_style
            });
            desc
        });

        layout.set_font_description(Some(&fonts[0]));
        layout.set_text("M");
        let (measured_width, measured_height) = layout.pixel_size();

        let leading = (2.0 * scale).round().max(1.0);
        let cell_width = f64::from(measured_width.max(1));
        let cell_height = f64::from(measured_height.max(1)) + leading;
        let baseline = layout.baseline() as f64 / f64::from(pango::SCALE) + leading / 2.0;

        Ok(Self {
            surface,
            cr,
            surface_size: (1, 1),
            text: Text {
                layout,
                fonts,
                layouts: layouts::Layouts::default(),
                baseline,
            },
            text_buf: String::new(),
            powerline_tiles: symbols::PowerlineTiles::default(),
            cell_width,
            cell_height,
            line: scale.round().max(1.0),
            gap: (2.0 * scale).round().max(2.0),
            cursor_size: (2.0 * scale).round().max(1.0),
            scale,
            cursor: Cursor::default(),
            cursor_opts: CursorConfig::default(),
            frame: None,
            damage: Vec::new(),
            dirty_rows: Vec::new(),
            row_snapshots: Vec::new(),
            scroll_reuse: None,
            last_preedit: String::new(),
            last_preedit_anchor: None,
            last_cursor: None,
            last_blink_on: true,
            has_blink: false,
            blink_on: true,
            force_full: true,
            last_origin: None,
            last_term_size: None,
            last_selection_bounds: None,
            last_url_revision: None,
            last_colors: [None; 259],
            last_reverse: false,
            last_accent: 0,
            last_graphics: None,
            virtual_layout: VirtualLayout::default(),
            had_trail: false,
        })
    }

    /// Update cursor rendering options and invalidate the next frame.
    pub fn configure(&mut self, opts: CursorConfig) {
        if self.cursor_opts != opts {
            self.cursor_opts = opts;
            self.force_full = true;
        }
    }

    /// Cell size in physical pixels.
    pub fn cell_size(&self) -> (u16, u16) {
        (clamp_u16(self.cell_width), clamp_u16(self.cell_height))
    }

    /// Physical-pixel y ranges (full width) changed by the last `draw`.
    pub fn damage(&self) -> &[Range<u32>] {
        &self.damage
    }

    /// Earliest instant at which the next frame may change.
    pub fn next_frame(&self) -> Option<Instant> {
        let frame = self.frame.as_ref()?;
        let mut next = frame.next;
        if self.has_blink {
            next = Some(match next {
                Some(existing) if existing <= frame.blink_next => existing,
                _ => frame.blink_next,
            });
        }
        next
    }

    /// Render the visible terminal grid into an RGB24 surface.
    ///
    /// The returned surface remains owned by this renderer and is valid until
    /// the next call to `draw`; clone it before reading `damage()`.
    pub fn draw(
        &mut self,
        term: &Terminal,
        width: u32,
        height: u32,
        origin: (u32, u32),
        focused: bool,
        preedit: &str,
    ) -> Result<&ImageSurface, Box<dyn Error>> {
        let resized = self.ensure_surface(width, height)?;
        let view = Viewport {
            origin,
            cols: usize::from(term.size.num_cols),
            rows: usize::from(term.size.num_lines),
        };

        let frame = self.cursor.sample(
            term,
            focused,
            !preedit.is_empty(),
            self.cursor_opts,
            Instant::now(),
        );
        self.blink_on = frame.blink_on;

        let selection_bounds = term.selection_bounds();
        let selection_changed = selection_bounds != self.last_selection_bounds;
        let url_active = term.url_mode_active();
        let url_revision = term.url_mode_revision();

        let mut full = self.force_full || resized;
        if self.last_url_revision != Some(url_revision) {
            full = true;
        }
        if self.last_origin != Some(origin)
            || self.last_term_size != Some(term.size)
            || self.last_colors != term.colors
            || self.last_reverse != term.reverse
            || self.last_accent != term.accent
        {
            full = true;
        }
        let graphics = term.graphics();
        let graphics_state = if graphics.is_empty() {
            None
        } else {
            Some((graphics.revision(), term.view()))
        };
        let has_virtual = graphics_state.is_some() && graphics.has_placeholder_dependency();
        let mut layout_changed =
            graphics_state != self.last_graphics || self.last_term_size != Some(term.size);
        full |= layout_changed;
        let trail_active = frame.has_trail();
        if trail_active || self.had_trail {
            full = true;
        }
        if self.row_snapshots.len() != view.rows {
            full = true;
        }

        let blink_changed = frame.blink_on != self.last_blink_on;
        let new_cursor = match (frame.shape, term.cursor()) {
            (Some(shape), Some((x, y))) if x < view.cols && y < view.rows => Some((shape, x, y)),
            _ => None,
        };
        let cursor_changed = new_cursor != self.last_cursor;
        let new_preedit_anchor = if preedit.is_empty() {
            None
        } else {
            term.ime_anchor()
                .filter(|&(x, y)| x < view.cols && y < view.rows)
        };
        let preedit_changed =
            self.last_preedit.as_str() != preedit || self.last_preedit_anchor != new_preedit_anchor;

        self.scroll_reuse = None;
        if !full
            && !term.mode.contains(crate::model::TermMode::ALT_SCREEN)
            && graphics.is_empty()
            && preedit.is_empty()
            && self.last_preedit.is_empty()
            && selection_bounds.is_none()
            && self.last_selection_bounds.is_none()
            && !url_active
            && !self.has_blink
            && let Some(shift) = self.reusable_scroll_shift(term, &view)
            && self.shift_surface_rows(view.origin.1, shift, view.rows, self.cell_height_px())?
        {
            self.row_snapshots.rotate_left(shift);
            for snapshot in &mut self.row_snapshots[view.rows - shift..] {
                snapshot.cells.clear();
                snapshot.stamp = None;
            }
            self.scroll_reuse = Some(shift);
        }

        self.dirty_rows.clear();
        if self.row_snapshots.len() != view.rows {
            self.row_snapshots
                .resize_with(view.rows, RowSnapshot::default);
        }
        let old_selection = self.last_selection_bounds;
        let mut any_blink = false;
        for (y, snapshot) in self.row_snapshots.iter_mut().enumerate() {
            let stamp = term.row_stamp(y);
            let selection_row_changed = selection_changed
                && (selection_touches_row(old_selection, y)
                    || selection_touches_row(selection_bounds, y));
            let fast = !selection_row_changed
                && snapshot.cells.len() == view.cols
                && stamp.is_some()
                && snapshot.stamp == stamp;
            if fast {
                any_blink |= snapshot.has_blink;
                if !full && blink_changed && snapshot.has_blink {
                    self.dirty_rows.push(y);
                }
                continue;
            }
            let row = term.row(y);
            let cols = view.cols.min(row.cells.len());
            // A placeholder can anchor children on other rows. Changes to
            // ordinary text, selection and cursor overlays leave the layout valid.
            if has_virtual && !layout_changed {
                layout_changed = snapshot.cells.len() != cols
                    || snapshot
                        .cells
                        .iter()
                        .zip(&row.cells[..cols])
                        .any(|(old, new)| {
                            (old.ch == PLACEHOLDER || new.ch == PLACEHOLDER)
                                && (old.ch != new.ch
                                    || old.extra != new.extra
                                    || old.style.fg != new.style.fg
                                    || old.style.underline_color != new.style.underline_color)
                        });
            }
            let (same, old_blink, new_blink) = snapshot.update(term, &row.cells, cols, y);
            snapshot.stamp = stamp;
            any_blink |= new_blink;
            if !full && (!same || (blink_changed && (old_blink || new_blink))) {
                self.dirty_rows.push(y);
            }
        }
        if layout_changed {
            self.virtual_layout = if has_virtual {
                graphics.virtual_layout(term)
            } else {
                VirtualLayout::default()
            };
            full = true;
        }
        if !full {
            if cursor_changed {
                if self.scroll_reuse.is_none()
                    && let Some((_, _, y)) = self.last_cursor
                {
                    self.dirty_rows.push(y);
                }
                if let Some((_, _, y)) = new_cursor {
                    self.dirty_rows.push(y);
                }
            }
            if preedit_changed {
                if let Some((_, y)) = self.last_preedit_anchor {
                    self.dirty_rows.push(y);
                }
                if let Some((_, y)) = new_preedit_anchor {
                    self.dirty_rows.push(y);
                }
            }
            // Redraw boundary rows so glyph overflow from discarded or new rows cannot leak.
            if let Some(shift) = self.scroll_reuse {
                let moved = view.rows - shift;
                self.dirty_rows.extend([0, moved - 1]);
                self.dirty_rows.extend((moved > 1).then_some(1));
                self.dirty_rows.extend(
                    self.last_cursor
                        .filter(|(_, _, y)| *y >= shift)
                        .map(|(_, _, y)| y - shift),
                );
                self.dirty_rows.extend(new_cursor.map(|(_, _, y)| y));
            }
            self.dirty_rows.sort_unstable();
            self.dirty_rows.dedup();
        }
        if !full
            && graphics_state.is_some()
            && !self.dirty_rows.is_empty()
            && graphics.scaled_intersects(
                term.size,
                term.view(),
                &self.dirty_rows,
                &self.virtual_layout,
            )
        {
            full = true;
        }
        self.has_blink = any_blink;

        self.last_cursor = new_cursor;
        self.last_blink_on = frame.blink_on;
        self.last_graphics = graphics_state;
        self.had_trail = trail_active;
        self.last_origin = Some(origin);
        self.last_term_size = Some(term.size);
        self.last_selection_bounds = selection_bounds;
        self.last_url_revision = Some(url_revision);
        self.last_colors = term.colors;
        self.last_reverse = term.reverse;
        self.last_accent = term.accent;
        if preedit_changed {
            self.last_preedit.clear();
            self.last_preedit.push_str(preedit);
            self.last_preedit_anchor = new_preedit_anchor;
        }

        self.damage.clear();
        if full {
            if height > 0 {
                self.damage.push(0..height);
            }
        } else if self.scroll_reuse.is_some() {
            let start = view.origin.1;
            let end = start
                .saturating_add((view.rows as u32).saturating_mul(self.cell_height_px()))
                .min(height);
            if start < end {
                self.damage.push(start..end);
            }
        } else {
            self.compute_damage(&view, height);
        }

        let rendered = if full {
            self.render_full(term, view, &frame, preedit)
        } else if self.damage.is_empty() {
            Ok(())
        } else {
            self.render_rows(term, view, width, height, &frame, preedit)
        };
        rendered?;

        self.force_full = false;
        self.frame = Some(frame);
        Ok(&self.surface)
    }

    fn ensure_surface(&mut self, width: u32, height: u32) -> Result<bool, Box<dyn Error>> {
        if self.surface_size == (width, height) {
            return Ok(false);
        }
        let w = i32::try_from(width).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "surface width is too large")
        })?;
        let h = i32::try_from(height).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "surface height is too large")
        })?;
        if w <= 0 || h <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "surface dimensions must be positive",
            )
            .into());
        }
        let surface = ImageSurface::create(Format::Rgb24, w, h)?;
        let cr = Context::new(&surface)?;
        self.surface = surface;
        self.cr = cr;
        self.surface_size = (width, height);
        Ok(true)
    }

    fn reusable_scroll_shift(&self, term: &Terminal, view: &Viewport) -> Option<usize> {
        let first = term.row_stamp(0)?;
        let shift = self
            .row_snapshots
            .iter()
            .position(|snapshot| snapshot.stamp == Some(first))?;
        let moved = view
            .rows
            .checked_sub(shift)
            .filter(|&moved| shift != 0 && moved != 0)?;
        for (y, snapshot) in self.row_snapshots[shift..].iter().enumerate() {
            if snapshot.stamp != Some(term.row_stamp(y)?) || snapshot.cells.len() != view.cols {
                return None;
            }
        }
        // Matching first/last anchors may mean an unchanged repeated screen; fall back instead of scanning every cell.
        if self.row_matches_snapshot(term, 0, view.cols)
            && self.row_matches_snapshot(term, view.rows - 1, view.cols)
        {
            return None;
        }
        if (moved..view.rows).any(|y| row_has_blink(term, y, view.cols)) {
            return None;
        }
        Some(shift)
    }

    fn row_matches_snapshot(&self, term: &Terminal, y: usize, cols: usize) -> bool {
        let row = term.row(y);
        let cols = cols.min(row.cells.len());
        let snapshot = &self.row_snapshots[y];
        snapshot.cells.len() == cols
            && snapshot
                .cells
                .iter()
                .take(cols)
                .enumerate()
                .all(|(x, old)| *old == CellSnapshot::new(term, &row.cells, x, y))
    }

    fn shift_surface_rows(
        &mut self,
        origin_y: u32,
        shift: usize,
        rows: usize,
        cell_height: u32,
    ) -> Result<bool, Box<dyn Error>> {
        let stride = self.surface.stride() as usize;
        let surface_height = self.surface.height() as usize;
        let cell_height = cell_height as usize;
        let origin_y = origin_y as usize;
        let moved = rows.saturating_sub(shift);
        let grid_end = rows
            .checked_mul(cell_height)
            .and_then(|height| origin_y.checked_add(height))
            .unwrap_or(usize::MAX);
        if moved == 0 || cell_height == 0 || stride == 0 || grid_end > surface_height {
            return Ok(false);
        }
        let Some(src_end) = grid_end.checked_mul(stride) else {
            return Ok(false);
        };
        let src_start = (origin_y + shift * cell_height) * stride;
        let dst_start = origin_y * stride;
        let dst_end = dst_start + (src_end - src_start);
        // Drop the old context so the surface is exclusive for pixel access; recreate it after.
        let scratch = Context::new(&ImageSurface::create(Format::Rgb24, 1, 1)?)?;
        drop(std::mem::replace(&mut self.cr, scratch));
        let copied = self.surface.data().ok().is_some_and(|mut data| {
            let bytes: &mut [u8] = &mut data;
            if bytes.get(src_start..src_end).is_none() || bytes.get(dst_start..dst_end).is_none() {
                return false;
            }
            bytes.copy_within(src_start..src_end, dst_start);
            true
        });
        self.cr = Context::new(&self.surface)?;
        Ok(copied)
    }

    fn compute_damage(&mut self, view: &Viewport, height: u32) {
        self.damage.clear();
        let cell_height = self.cell_height_px();
        let origin_y = view.origin.1;
        for &row in &self.dirty_rows {
            let row_index = u32::try_from(row).unwrap_or(u32::MAX);
            let top = origin_y.saturating_add(row_index.saturating_mul(cell_height));
            let bottom = top.saturating_add(cell_height).min(height);
            let top = top.min(height);
            if top >= bottom {
                continue;
            }
            if let Some(last) = self.damage.last_mut()
                && top <= last.end
            {
                last.end = last.end.max(bottom);
            } else {
                self.damage.push(top..bottom);
            }
        }
    }

    fn saved(
        &mut self,
        draw: impl FnOnce(&mut Self) -> Result<(), Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        self.cr.save()?;
        let result = draw(self);
        let restored = self.cr.restore();
        result?;
        restored?;
        Ok(())
    }

    fn render_full(
        &mut self,
        term: &Terminal,
        view: Viewport,
        frame: &Frame,
        preedit: &str,
    ) -> Result<(), Box<dyn Error>> {
        let screen_bg = resolve_default(Color::Background, &term.colors, term.reverse);
        let graphics_empty = term.graphics().is_empty();
        let (cell_width, cell_height) = self.cell_px();
        let grid_width = f64::from(cell_width) * view.cols as f64;
        let grid_height = f64::from(cell_height) * view.rows as f64;
        let origin_x = f64::from(view.origin.0);
        let origin_y = f64::from(view.origin.1);

        self.saved(|this| {
            this.cr.new_path();
            this.cr.set_operator(Operator::Source);
            set_rgb(&this.cr, screen_bg);
            this.cr.paint()?;
            this.cr.set_operator(Operator::Over);
            this.cr.set_antialias(Antialias::None);

            this.saved(|this| {
                this.cr.translate(origin_x, origin_y);
                this.cr.rectangle(0.0, 0.0, grid_width, grid_height);
                this.cr.clip();
                this.draw_grid_content(term, view, 0..view.rows, graphics_empty)
            })?;

            this.saved(|this| {
                this.cr
                    .rectangle(origin_x, origin_y, grid_width, grid_height);
                this.cr.clip();
                this.cr.set_antialias(Antialias::Default);
                this.draw_overlays(term, view, frame, preedit)
            })
        })
    }

    fn render_rows(
        &mut self,
        term: &Terminal,
        view: Viewport,
        width: u32,
        height: u32,
        frame: &Frame,
        preedit: &str,
    ) -> Result<(), Box<dyn Error>> {
        let screen_bg = resolve_default(Color::Background, &term.colors, term.reverse);
        let graphics_empty = term.graphics().is_empty();
        let (cell_width, cell_height) = self.cell_px();
        let grid_width = f64::from(cell_width) * view.cols as f64;
        let grid_height = f64::from(cell_height) * view.rows as f64;
        let origin_x = f64::from(view.origin.0);
        let origin_y = f64::from(view.origin.1);
        let width_f = f64::from(width);
        let height_f = f64::from(height);

        self.saved(|this| {
            this.cr.new_path();
            let mut index = 0;
            while index < this.dirty_rows.len() {
                let start_row = this.dirty_rows[index];
                let mut end_row = start_row + 1;
                while index + 1 < this.dirty_rows.len() && this.dirty_rows[index + 1] == end_row {
                    end_row += 1;
                    index += 1;
                }
                index += 1;

                let band_top = (origin_y + start_row as f64 * f64::from(cell_height)).min(height_f);
                let band_bottom =
                    (origin_y + end_row as f64 * f64::from(cell_height)).min(height_f);
                if band_top >= band_bottom {
                    continue;
                }
                let band_height = band_bottom - band_top;

                this.cr.set_operator(Operator::Source);
                set_rgb(&this.cr, screen_bg);
                this.cr.rectangle(0.0, band_top, width_f, band_height);
                this.cr.fill()?;
                this.cr.set_operator(Operator::Over);
                this.cr.set_antialias(Antialias::None);

                this.saved(|this| {
                    this.cr.rectangle(0.0, band_top, width_f, band_height);
                    this.cr.clip();
                    this.cr
                        .rectangle(origin_x, origin_y, grid_width, grid_height);
                    this.cr.clip();
                    this.cr.translate(origin_x, origin_y);
                    this.draw_grid_content(term, view, start_row..end_row, graphics_empty)
                })?;
            }

            if !this.damage.is_empty() {
                this.saved(|this| {
                    for range in &this.damage {
                        this.cr.rectangle(
                            0.0,
                            f64::from(range.start),
                            width_f,
                            f64::from(range.end - range.start),
                        );
                    }
                    this.cr.clip();
                    this.cr
                        .rectangle(origin_x, origin_y, grid_width, grid_height);
                    this.cr.clip();
                    this.cr.set_antialias(Antialias::Default);
                    this.draw_overlays(term, view, frame, preedit)
                })?;
            }
            Ok(())
        })
    }

    fn draw_grid_content(
        &mut self,
        term: &Terminal,
        view: Viewport,
        rows: Range<usize>,
        graphics_empty: bool,
    ) -> Result<(), Box<dyn Error>> {
        if !graphics_empty {
            term.graphics()
                .paint(&self.cr, Layer::BelowBackground, term, &self.virtual_layout)?;
        }
        self.draw_backgrounds(term, view, rows.clone())?;
        if !graphics_empty {
            term.graphics()
                .paint(&self.cr, Layer::BelowText, term, &self.virtual_layout)?;
        }
        self.cr.set_antialias(Antialias::Default);
        self.draw_text(term, view, rows, graphics_empty)?;
        if !graphics_empty {
            term.graphics()
                .paint(&self.cr, Layer::AboveText, term, &self.virtual_layout)?;
        }
        Ok(())
    }

    fn draw_backgrounds(
        &self,
        term: &Terminal,
        view: Viewport,
        rows: Range<usize>,
    ) -> Result<(), Box<dyn Error>> {
        let screen_bg = resolve_default(Color::Background, &term.colors, term.reverse);
        for y in rows {
            let row = term.row(y);
            let cols = view.cols.min(row.cells.len());
            let mut x = 0;
            while x < cols {
                let cell = &row.cells[x];
                let selected = is_selected(term, &row.cells, x, y);
                let (_, bg) = cell_colors(term, cell, selected);
                let start = x;
                x += 1;
                while x < cols {
                    let next = &row.cells[x];
                    let next_selected = is_selected(term, &row.cells, x, y);
                    let (_, next_bg) = cell_colors(term, next, next_selected);
                    if next_bg != bg {
                        break;
                    }
                    x += 1;
                }
                if bg != screen_bg {
                    let left = start as f64 * self.cell_width;
                    let top = y as f64 * self.cell_height;
                    let width = (x - start) as f64 * self.cell_width;
                    set_rgb(&self.cr, bg);
                    self.fill_rect(left, top, width, self.cell_height)?;
                }
            }
        }
        Ok(())
    }

    fn draw_text(
        &mut self,
        term: &Terminal,
        view: Viewport,
        rows: Range<usize>,
        graphics_empty: bool,
    ) -> Result<(), Box<dyn Error>> {
        for y in rows {
            let row = term.row(y);
            let cols = view.cols.min(row.cells.len());
            let top = y as f64 * self.cell_height;
            let mut x = 0;
            while x < cols {
                let cell = &row.cells[x];
                if cell.width == 0 {
                    x += 1;
                    continue;
                }
                let span = usize::from(cell.width.max(1)).min(cols - x);
                if !self.cell_visible(cell) {
                    x += span;
                    continue;
                }
                let selected = is_selected(term, &row.cells, x, y);

                if is_ascii_cell(cell) {
                    let start = x;
                    let style = cell.style;
                    let (fg, bg) = cell_colors(term, cell, selected);
                    let run_fg = dimmed(fg, bg, style.flags.contains(StyleFlags::DIM));
                    self.text_buf.clear();
                    self.text_buf.push(cell.ch);
                    x += 1;
                    while x < cols {
                        let next = &row.cells[x];
                        if !self.cell_visible(next)
                            || !is_ascii_cell(next)
                            || next.style != style
                            || is_selected(term, &row.cells, x, y) != selected
                        {
                            break;
                        }
                        self.text_buf.push(next.ch);
                        x += 1;
                    }
                    let count = x - start;
                    let left = start as f64 * self.cell_width;
                    let full_width = count as f64 * self.cell_width;
                    let trimmed = self.text_buf.trim_end_matches(' ').len();
                    set_rgb(&self.cr, run_fg);
                    if trimmed != 0 {
                        let text_width = trimmed as f64 * self.cell_width;
                        let variant = font_variant(style);
                        self.text.draw_run(
                            &self.cr,
                            &self.text_buf[..trimmed],
                            left,
                            top,
                            text_width,
                            variant,
                        )?;
                    }
                    self.draw_decorations(term, left, top, full_width, style, run_fg)?;
                    continue;
                }

                let allow_tile = graphics_empty
                    && symbols::is_half_circle(cell.ch)
                    && self.previous_cell_safe(&row.cells, x);
                let cell_box_width = span as f64 * self.cell_width;
                let max_width =
                    if span == 1 && can_borrow_next_cell(term, &row.cells, x, y, cols, selected) {
                        2.0 * self.cell_width
                    } else {
                        cell_box_width
                    };
                self.draw_cell(
                    term,
                    cell,
                    selected,
                    (x as f64 * self.cell_width, top, cell_box_width),
                    max_width,
                    None,
                    allow_tile,
                )?;
                x += span;
            }
        }
        Ok(())
    }

    fn previous_cell_safe(&self, cells: &[Cell], x: usize) -> bool {
        if x == 0 {
            return true;
        }
        let prev = &cells[x - 1];
        if prev.width != 1 {
            return false;
        }
        if !self.cell_visible(prev) {
            return true;
        }
        prev.extra.is_empty() && (prev.ch == ' ' || symbols::is_symbol(prev.ch))
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_cell(
        &mut self,
        term: &Terminal,
        cell: &Cell,
        selected: bool,
        rect: (f64, f64, f64),
        max_width: f64,
        fg_override: Option<u32>,
        allow_tile: bool,
    ) -> Result<(), Box<dyn Error>> {
        if !self.cell_visible(cell) {
            return Ok(());
        }
        let (left, top, width) = rect;
        let (fg, bg) = cell_colors(term, cell, selected);
        let fg = dimmed(
            fg_override.unwrap_or(fg),
            bg,
            cell.style.flags.contains(StyleFlags::DIM),
        );

        let has_text = !(cell.ch == ' ' && cell.extra.is_empty());

        set_rgb(&self.cr, fg);
        let tile_colors = (allow_tile && fg_override.is_none()).then_some((fg, bg));
        let symbol = has_text
            && cell.width == 1
            && cell.extra.is_empty()
            && symbols::draw(
                &self.cr,
                &mut self.powerline_tiles,
                cell.ch,
                (left, top, width, self.cell_height),
                tile_colors,
            )?;
        if has_text && !symbol {
            self.text_buf.clear();
            self.text_buf.push(cell.ch);
            self.text_buf.push_str(&cell.extra);
            let variant = font_variant(cell.style);
            self.text.draw_glyph(
                &self.cr,
                &self.text_buf,
                left,
                top,
                width,
                max_width,
                self.cell_height,
                variant,
            )?;
        }
        self.draw_decorations(term, left, top, width, cell.style, fg)?;
        Ok(())
    }

    fn draw_decorations(
        &self,
        term: &Terminal,
        left: f64,
        top: f64,
        width: f64,
        style: Style,
        fg: u32,
    ) -> Result<(), Box<dyn Error>> {
        if style.flags.contains(StyleFlags::STRIKE) {
            set_rgb(&self.cr, fg);
            let y = top + (self.cell_height / 2.0).floor();
            self.fill_rect(left, y, width, self.line)?;
        }
        if style.flags.contains(StyleFlags::UNDERLINE) {
            let color = if style.underline_color == Color::Foreground {
                fg
            } else {
                resolve_default(style.underline_color, &term.colors, term.reverse)
            };
            set_rgb(&self.cr, color);
            let bottom = top + self.cell_height;
            let height = self.line.min(self.cell_height);
            let y = (bottom - self.gap).max(top);
            self.fill_rect(left, y, width, height)?;
        }
        Ok(())
    }

    fn draw_overlays(
        &mut self,
        term: &Terminal,
        view: Viewport,
        frame: &Frame,
        preedit: &str,
    ) -> Result<(), Box<dyn Error>> {
        let cursor_color = palette::resolve(Color::Cursor, &term.colors);
        if frame.has_trail() {
            let shape = frame.shape.unwrap_or(term.cursor_shape);
            if let Some(geometry) = self.cursor_geometry(term, view, shape) {
                let head = (geometry.x, geometry.y, geometry.width, geometry.height);
                frame.draw_trail(
                    &self.cr,
                    head,
                    (self.cell_width, self.cell_height),
                    cursor_color,
                )?;
            }
        }
        if let Some(shape) = frame.shape
            && let Some(geometry) = self.cursor_geometry(term, view, shape)
        {
            self.draw_cursor_shape(term, geometry, shape)?;
        }
        if !preedit.is_empty() {
            self.draw_preedit(term, view, preedit)?;
        }
        self.draw_url_hints(term, view)?;
        Ok(())
    }

    fn draw_url_hints(&self, term: &Terminal, view: Viewport) -> Result<(), Box<dyn Error>> {
        let hints = term.url_hints();
        if hints.is_empty() {
            return Ok(());
        }

        let url_color = palette::resolve(Color::Indexed(3), &term.colors);
        let label_fg = palette::resolve(Color::Indexed(0), &term.colors);
        let line_height = self.line.min(self.cell_height);

        set_rgb(&self.cr, url_color);
        for hint in hints {
            for span in &hint.spans {
                if span.row >= view.rows || span.start_col >= view.cols {
                    continue;
                }
                let end_col = span.end_col.min(view.cols);
                if end_col <= span.start_col {
                    continue;
                }
                let left = f64::from(view.origin.0) + span.start_col as f64 * self.cell_width;
                let top = f64::from(view.origin.1) + span.row as f64 * self.cell_height;
                let width = (end_col - span.start_col) as f64 * self.cell_width;
                let y = (top + self.cell_height - self.gap).max(top);
                self.fill_rect(left, y, width, line_height)?;
            }
        }

        for hint in hints {
            if hint.row >= view.rows || hint.col >= view.cols {
                continue;
            }
            let left = f64::from(view.origin.0) + hint.col as f64 * self.cell_width;
            let top = f64::from(view.origin.1) + hint.row as f64 * self.cell_height;
            set_rgb(&self.cr, url_color);
            self.fill_rect(left, top, self.cell_width, self.cell_height)?;

            let mut buf = [0u8; 4];
            let label = hint.label.to_ascii_uppercase().encode_utf8(&mut buf);
            self.text
                .layout
                .set_font_description(Some(&self.text.fonts[1]));
            self.text.layout.set_text(label);
            let (measured, _) = self.text.layout.pixel_size();
            if measured <= 0 {
                continue;
            }
            set_rgb(&self.cr, label_fg);
            let layout_baseline = self.text.layout.baseline() as f64 / f64::from(pango::SCALE);
            let baseline_y = top + self.text.baseline - layout_baseline;
            show_layout_at(
                &self.cr,
                LayoutPaint::Layout(&self.text.layout),
                baseline_y,
                left,
                f64::from(measured),
                measured,
            )?;
        }
        Ok(())
    }

    fn cursor_geometry(
        &self,
        term: &Terminal,
        view: Viewport,
        shape: CursorShape,
    ) -> Option<CursorGeometry> {
        let (mut col, row) = term.cursor()?;
        if row >= view.rows || col >= view.cols {
            return None;
        }
        let row_data = term.row(row);
        let cols = view.cols.min(row_data.cells.len());
        if col >= cols {
            return None;
        }
        if matches!(shape, CursorShape::Block) && row_data.cells[col].width == 0 && col > 0 {
            col -= 1;
        }
        let cell = &row_data.cells[col];
        let left = f64::from(view.origin.0) + col as f64 * self.cell_width;
        let top = f64::from(view.origin.1) + row as f64 * self.cell_height;
        let (x, y, width, height) = match shape {
            CursorShape::Block => {
                let span = usize::from(cell.width.max(1)).min(cols - col);
                (left, top, span as f64 * self.cell_width, self.cell_height)
            }
            CursorShape::Underline => {
                let height = self.cursor_size.min(self.cell_height);
                (
                    left,
                    top + self.cell_height - height,
                    self.cell_width,
                    height,
                )
            }
            CursorShape::Beam => {
                let width = (f64::from(self.cursor_opts.beam_width) * self.scale)
                    .round()
                    .max(1.0)
                    .min(self.cell_width);
                let height = (self.cell_height * f64::from(self.cursor_opts.beam_height_percent)
                    / 100.0)
                    .round()
                    .max(1.0)
                    .min(self.cell_height);
                let y = top + ((self.cell_height - height) / 2.0).floor();
                (left, y, width, height)
            }
            CursorShape::Hollow => (left, top, self.cell_width, self.cell_height),
        };
        Some(CursorGeometry {
            col,
            row,
            x,
            y,
            width,
            height,
        })
    }

    fn draw_cursor_shape(
        &mut self,
        term: &Terminal,
        geometry: CursorGeometry,
        shape: CursorShape,
    ) -> Result<(), Box<dyn Error>> {
        set_rgb(&self.cr, palette::resolve(Color::Cursor, &term.colors));
        match shape {
            CursorShape::Block => {
                self.fill_rect(geometry.x, geometry.y, geometry.width, geometry.height)?;
                let row = term.row(geometry.row);
                let cell = &row.cells[geometry.col];
                let selected = is_selected(term, &row.cells, geometry.col, geometry.row);
                let actual_bg = palette::resolve(Color::Background, &term.colors);
                self.draw_cell(
                    term,
                    cell,
                    selected,
                    (geometry.x, geometry.y, geometry.width),
                    geometry.width,
                    Some(actual_bg),
                    false,
                )?;
            }
            CursorShape::Underline | CursorShape::Beam => {
                self.fill_rect(geometry.x, geometry.y, geometry.width, geometry.height)?;
            }
            CursorShape::Hollow => {
                if geometry.width > self.line && geometry.height > self.line {
                    self.cr.set_line_width(self.line);
                    self.cr.rectangle(
                        geometry.x + self.line / 2.0,
                        geometry.y + self.line / 2.0,
                        geometry.width - self.line,
                        geometry.height - self.line,
                    );
                    self.cr.stroke()?;
                } else {
                    self.fill_rect(geometry.x, geometry.y, geometry.width, geometry.height)?;
                }
            }
        }
        Ok(())
    }

    fn draw_preedit(
        &self,
        term: &Terminal,
        view: Viewport,
        preedit: &str,
    ) -> Result<(), Box<dyn Error>> {
        let Some((x, y)) = term.ime_anchor() else {
            return Ok(());
        };
        if y >= view.rows || x >= view.cols {
            return Ok(());
        }

        self.text
            .layout
            .set_font_description(Some(&self.text.fonts[0]));
        self.text.layout.set_text(preedit);
        let (measured, _) = self.text.layout.pixel_size();
        if measured <= 0 {
            return Ok(());
        }
        let width = f64::from(measured);
        let grid_width = view.cols as f64 * self.cell_width;
        let left = f64::from(view.origin.0)
            + (x as f64 * self.cell_width).min((grid_width - width).max(0.0));
        let top = f64::from(view.origin.1) + y as f64 * self.cell_height;

        let fg = palette::resolve(Color::Foreground, &term.colors);
        let bg = palette::resolve(Color::Background, &term.colors);
        set_rgb(&self.cr, fg);
        self.fill_rect(left, top, width, self.cell_height)?;

        set_rgb(&self.cr, bg);
        let layout_baseline = self.text.layout.baseline() as f64 / f64::from(pango::SCALE);
        let baseline_y = top + self.text.baseline - layout_baseline;
        show_layout_at(
            &self.cr,
            LayoutPaint::Layout(&self.text.layout),
            baseline_y,
            left,
            width,
            measured,
        )?;
        let height = self.line.min(self.cell_height);
        let underline_y = (top + self.cell_height - self.gap).max(top);
        self.fill_rect(left, underline_y, width, height)?;
        Ok(())
    }

    fn fill_rect(&self, x: f64, y: f64, width: f64, height: f64) -> Result<(), Box<dyn Error>> {
        if width <= 0.0 || height <= 0.0 {
            return Ok(());
        }
        self.cr.rectangle(x, y, width, height);
        self.cr.fill()?;
        Ok(())
    }

    fn cell_px(&self) -> (u32, u32) {
        (
            self.cell_width.round() as u32,
            self.cell_height.round() as u32,
        )
    }

    fn cell_height_px(&self) -> u32 {
        self.cell_height.round() as u32
    }

    fn cell_visible(&self, cell: &Cell) -> bool {
        !cell.style.flags.contains(StyleFlags::HIDDEN)
            && cell.ch != PLACEHOLDER
            && !(cell.style.flags.contains(StyleFlags::BLINK) && !self.blink_on)
    }
}

#[derive(Clone, Copy)]
enum LayoutPaint<'a> {
    Layout(&'a pango::Layout),
    Line {
        line: &'a pango::LayoutLine,
        baseline: f64,
    },
}

fn show_layout_unscaled(
    cr: &Context,
    paint: LayoutPaint<'_>,
    y: f64,
    left: f64,
) -> Result<(), Box<dyn Error>> {
    match paint {
        LayoutPaint::Layout(layout) => {
            cr.move_to(left, y);
            pangocairo::functions::show_layout(cr, layout);
        }
        LayoutPaint::Line { line, baseline } => {
            cr.move_to(left, y + baseline);
            pangocairo::functions::show_layout_line(cr, line);
        }
    }
    Ok(())
}

fn show_layout_uniform(
    cr: &Context,
    paint: LayoutPaint<'_>,
    clip: (f64, f64, f64, f64),
    origin: (f64, f64),
    scale: f64,
) -> Result<(), Box<dyn Error>> {
    let baseline = match paint {
        LayoutPaint::Layout(_) => 0.0,
        LayoutPaint::Line { baseline, .. } => baseline,
    };
    cr.save()?;
    cr.rectangle(clip.0, clip.1, clip.2, clip.3);
    cr.clip();
    cr.translate(origin.0, origin.1);
    cr.scale(scale, scale);
    cr.move_to(0.0, baseline);
    match paint {
        LayoutPaint::Layout(layout) => pangocairo::functions::show_layout(cr, layout),
        LayoutPaint::Line { line, .. } => pangocairo::functions::show_layout_line(cr, line),
    }
    cr.restore()?;
    Ok(())
}

fn can_borrow_next_cell(
    term: &Terminal,
    cells: &[Cell],
    x: usize,
    y: usize,
    cols: usize,
    selected: bool,
) -> bool {
    let next_x = x + 1;
    if next_x >= cols {
        return false;
    }
    let next = &cells[next_x];
    if next.width != 1
        || next.ch != ' '
        || !next.extra.is_empty()
        || next
            .style
            .flags
            .intersects(StyleFlags::UNDERLINE | StyleFlags::STRIKE)
    {
        return false;
    }
    let next_selected = is_selected(term, cells, next_x, y);
    if next_selected != selected {
        return false;
    }
    let (_, bg) = cell_colors(term, &cells[x], selected);
    let (_, next_bg) = cell_colors(term, next, next_selected);
    next_bg == bg
}

fn show_layout_at(
    cr: &Context,
    paint: LayoutPaint<'_>,
    y: f64,
    left: f64,
    target_width: f64,
    measured: i32,
) -> Result<(), Box<dyn Error>> {
    if measured <= 0 || target_width <= 0.0 {
        return Ok(());
    }
    let baseline = match paint {
        LayoutPaint::Layout(_) => 0.0,
        LayoutPaint::Line { baseline, .. } => baseline,
    };
    let draw = |context: &Context| match paint {
        LayoutPaint::Layout(layout) => pangocairo::functions::show_layout(context, layout),
        LayoutPaint::Line { line, .. } => pangocairo::functions::show_layout_line(context, line),
    };
    let scale_x = target_width / f64::from(measured);
    if (scale_x - 1.0).abs() > 0.001 {
        cr.save()?;
        cr.translate(left, y);
        cr.scale(scale_x, 1.0);
        cr.move_to(0.0, baseline);
        draw(cr);
        cr.restore()?;
    } else {
        cr.move_to(left, y + baseline);
        draw(cr);
    }
    Ok(())
}

fn font_variant(style: Style) -> usize {
    usize::from(style.flags.contains(StyleFlags::BOLD))
        | (usize::from(style.flags.contains(StyleFlags::ITALIC)) << 1)
}

fn selection_touches_row(bounds: Option<(usize, usize, usize, usize)>, y: usize) -> bool {
    let Some((_, y0, _, y1)) = bounds else {
        return false;
    };
    y >= y0.min(y1) && y <= y0.max(y1)
}

fn clamp_u16(value: f64) -> u16 {
    u16::try_from(value.round().max(1.0) as u32).unwrap_or(u16::MAX)
}

fn set_rgb(cr: &Context, hex: u32) {
    let r = f64::from((hex >> 16) & 0xff) / 255.0;
    let g = f64::from((hex >> 8) & 0xff) / 255.0;
    let b = f64::from(hex & 0xff) / 255.0;
    cr.set_source_rgb(r, g, b);
}

fn resolve_default(color: Color, colors: &Colors, reverse: bool) -> u32 {
    if reverse {
        match color {
            Color::Foreground => palette::resolve(Color::Background, colors),
            Color::Background => palette::resolve(Color::Foreground, colors),
            _ => palette::resolve(color, colors),
        }
    } else {
        palette::resolve(color, colors)
    }
}

fn cell_colors(term: &Terminal, cell: &Cell, selected: bool) -> (u32, u32) {
    if selected {
        let fg = palette::resolve(Color::Background, &term.colors);
        return (fg, term.accent);
    }
    let mut fg = resolve_default(cell.style.fg, &term.colors, term.reverse);
    let mut bg = resolve_default(cell.style.bg, &term.colors, term.reverse);
    if cell.style.flags.contains(StyleFlags::INVERSE) {
        std::mem::swap(&mut fg, &mut bg);
    }
    (fg, bg)
}

fn is_selected(term: &Terminal, cells: &[Cell], x: usize, y: usize) -> bool {
    let mut selected = term.selected(x, y);
    if cells[x].width == 2 {
        if let Some(spacer) = cells.get(x + 1)
            && spacer.width == 0
        {
            selected |= term.selected(x + 1, y);
        }
    } else if cells[x].width == 0 && x > 0 && cells[x - 1].width == 2 {
        selected |= term.selected(x - 1, y);
    }
    selected
}

fn dimmed(fg: u32, bg: u32, dim: bool) -> u32 {
    if !dim {
        return fg;
    }
    let blend = |shift: u32| {
        let f = (fg >> shift) & 0xff;
        let b = (bg >> shift) & 0xff;
        ((f + b) / 2) << shift
    };
    blend(16) | blend(8) | blend(0)
}

fn is_ascii_cell(cell: &Cell) -> bool {
    cell.width == 1
        && cell.extra.is_empty()
        && cell.ch.is_ascii()
        && !cell.ch.is_ascii_control()
        && !cell.style.flags.contains(StyleFlags::HIDDEN)
}

fn row_has_blink(term: &Terminal, y: usize, cols: usize) -> bool {
    let row = term.row(y);
    row.cells
        .iter()
        .take(cols)
        .enumerate()
        .any(|(x, _)| CellSnapshot::new(term, &row.cells, x, y).has_blink())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use super::*;

    mod symbol_tests;

    #[test]
    fn cell_snapshot_stays_compact() {
        assert!(std::mem::size_of::<CellSnapshot>() <= 32);
        assert!(std::mem::size_of::<Cell>() <= 32);
    }

    fn setup(cols: u16, rows: u16, scale: f64, input: &[u8]) -> (Renderer, Terminal, (u16, u16)) {
        let renderer = Renderer::new("Monospace 12", scale).unwrap();
        let cell = renderer.cell_size();
        let mut term = Terminal::new(WindowSize {
            num_cols: cols,
            num_lines: rows,
            cell_width: cell.0,
            cell_height: cell.1,
        });
        term.feed(input);
        (renderer, term, cell)
    }

    fn pixel(data: &[u8], stride: usize, x: usize, y: usize) -> u32 {
        let offset = y * stride + x * 4;
        let bytes = [
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ];
        u32::from_ne_bytes(bytes) & 0x00ff_ffff
    }

    fn surface_bytes(image: &ImageSurface) -> Vec<u8> {
        let mut bytes = Vec::new();
        image.with_data(|data| bytes = data.to_vec()).unwrap();
        bytes
    }

    fn fresh_surface_bytes(
        scale: f64,
        term: &Terminal,
        width: u32,
        height: u32,
        origin: (u32, u32),
        focused: bool,
        preedit: &str,
    ) -> Vec<u8> {
        let mut fresh = Renderer::new("Monospace 12", scale).unwrap();
        let image = fresh
            .draw(term, width, height, origin, focused, preedit)
            .unwrap()
            .clone();
        surface_bytes(&image)
    }

    fn draw_checked(
        renderer: &mut Renderer,
        term: &Terminal,
        width: u32,
        height: u32,
        damage: Option<Range<u32>>,
    ) -> ImageSurface {
        let expected = damage.as_slice();
        let (actual, image) = draw_frame(renderer, term, width, height, (0, 0), false, "");
        assert_eq!(actual, expected);
        assert_eq!(
            surface_bytes(&image),
            fresh_surface_bytes(1.0, term, width, height, (0, 0), false, "")
        );
        image
    }

    fn solid_rgb(width: u16, height: u16, rgb: [u8; 3]) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height) * 3);
        for _ in 0..usize::from(width) * usize::from(height) {
            pixels.extend_from_slice(&rgb);
        }
        pixels
    }

    fn place_image(
        term: &mut Terminal,
        position: (u16, u16),
        id: u32,
        size: (u16, u16),
        rgb: [u8; 3],
        options: &str,
    ) {
        let (row, col) = position;
        term.feed(format!("\x1b[{row};{col}H").as_bytes());
        let encoded = STANDARD.encode(solid_rgb(size.0, size.1, rgb));
        let command = format!(
            "\x1b_Ga=T,i={id},s={},v={},f=24,{options};{encoded}\x1b\\",
            size.0, size.1
        );
        term.feed(command.as_bytes());
    }

    fn pixel_at(image: &ImageSurface, x: usize, y: usize) -> u32 {
        let stride = image.stride() as usize;
        let mut value = 0;
        image
            .with_data(|data| value = pixel(data, stride, x, y))
            .unwrap();
        value
    }

    fn color_count(image: &ImageSurface, width: usize, height: usize, rgb: u32) -> usize {
        let stride = image.stride() as usize;
        let mut count = 0;
        image
            .with_data(|data| {
                for y in 0..height {
                    for x in 0..width {
                        if pixel(data, stride, x, y) == rgb {
                            count += 1;
                        }
                    }
                }
            })
            .unwrap();
        count
    }

    fn luma(rgb: u32) -> u32 {
        let r = (rgb >> 16) & 0xff;
        let g = (rgb >> 8) & 0xff;
        let b = rgb & 0xff;
        299 * r + 587 * g + 114 * b
    }

    fn draw_frame(
        renderer: &mut Renderer,
        term: &Terminal,
        width: u32,
        height: u32,
        origin: (u32, u32),
        focused: bool,
        preedit: &str,
    ) -> (Vec<Range<u32>>, ImageSurface) {
        let image = renderer
            .draw(term, width, height, origin, focused, preedit)
            .unwrap()
            .clone();
        let damage = renderer.damage().to_vec();
        (damage, image)
    }

    fn draw_bytes(
        renderer: &mut Renderer,
        term: &Terminal,
        width: u32,
        height: u32,
        origin: (u32, u32),
        focused: bool,
        preedit: &str,
    ) -> (Vec<Range<u32>>, Vec<u8>) {
        let image = renderer
            .draw(term, width, height, origin, focused, preedit)
            .unwrap()
            .clone();
        let damage = renderer.damage().to_vec();
        (damage, surface_bytes(&image))
    }

    #[test]
    fn direct_single_line_matches_show_layout_for_representative_text() {
        let scale = 1.25;
        let mut renderer = Renderer::new("Monospace 12", scale).unwrap();
        let baseline_offset = renderer.text.baseline;
        let width = 160;
        let height = 64;
        let top = 7.3;
        let left = 12.5;
        let origin = (3.5, 4.25);

        for (text, variant, width_factor) in [
            ("A", 0, 1.0),
            ("中", 0, 1.0),
            ("中文", 1, 1.0),
            ("e\u{301}", 2, 1.0),
            ("😀", 0, 1.0),
            ("שלום", 0, 1.0),
            ("abcאבג", 3, 1.0),
            ("中A", 0, 0.5),
            ("abc", 0, 1.5),
        ] {
            let (layout, line, measured, _, layout_baseline) = renderer.text.layouts.get_line(
                &renderer.text.layout,
                &renderer.text.fonts,
                variant,
                text,
            );
            let line = line.unwrap_or_else(|| panic!("{text:?} should have a cached line"));
            let y = top + baseline_offset - layout_baseline;
            let target_width = f64::from(measured) * width_factor;
            let render = |draw_line: bool| {
                let surface = ImageSurface::create(Format::ARgb32, width, height).unwrap();
                let cr = Context::new(&surface).unwrap();
                cr.set_source_rgb(1.0, 1.0, 1.0);
                cr.paint().unwrap();
                cr.set_source_rgb(0.0, 0.0, 0.0);
                cr.translate(origin.0, origin.1);
                let paint = if draw_line {
                    LayoutPaint::Line {
                        line,
                        baseline: layout_baseline,
                    }
                } else {
                    LayoutPaint::Layout(layout)
                };
                show_layout_at(&cr, paint, y, left, target_width, measured).unwrap();
                drop(cr);
                let mut bytes = Vec::new();
                surface.with_data(|data| bytes = data.to_vec()).unwrap();
                bytes
            };
            let expected = render(false);
            let actual = render(true);
            assert!(
                expected == actual,
                "text={text:?} variant={variant} width_factor={width_factor}"
            );
        }

        let (_, broken_line, _, _, _) =
            renderer
                .text
                .layouts
                .get_line(&renderer.text.layout, &renderer.text.fonts, 0, "a\nb");
        assert!(broken_line.is_none(), "line breaks must fall back");
    }

    #[test]
    fn text_draws_visible_foreground_pixels() {
        let (mut renderer, term, cell) = setup(4, 2, 1.0, b"A");
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 2;
        let bg = palette::resolve(Color::Background, &term.colors);
        let fg = palette::resolve(Color::Foreground, &term.colors);
        let (_, surface) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        let stride = surface.stride() as usize;
        let mut ink = 0usize;
        let mut background = 0usize;
        surface
            .with_data(|data| {
                for y in 0..usize::from(cell.1) {
                    for x in 0..usize::from(cell.0) {
                        match pixel(data, stride, x, y) {
                            p if p == fg => ink += 1,
                            p if p == bg => background += 1,
                            _ => ink += 1,
                        }
                    }
                }
            })
            .unwrap();
        assert!(ink > 0, "glyph should draw non-background pixels");
        assert!(background > 0, "cell should keep background pixels");
    }

    #[test]
    fn selection_draws_accent_and_inverted_text_pixels() {
        let (mut renderer, mut term, cell) = setup(5, 2, 1.0, b"AAAA");
        term.start_selection(0, 0);
        term.update_selection(1, 0);
        let width = u32::from(cell.0) * 5;
        let height = u32::from(cell.1) * 2;
        let accent = term.accent;
        let bg = palette::resolve(Color::Background, &term.colors);
        let (_, surface) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        let stride = surface.stride() as usize;
        let cw = usize::from(cell.0);
        let ch = usize::from(cell.1);
        surface
            .with_data(|data| {
                for col in 0..2 {
                    assert_eq!(
                        pixel(data, stride, col * cw, ch - 1),
                        accent,
                        "selected cell {col} background"
                    );
                    assert_eq!(
                        pixel(data, stride, col * cw, 2 * ch - 1),
                        bg,
                        "row below selection at column {col}"
                    );
                }
                for col in 2..4 {
                    assert_eq!(
                        pixel(data, stride, col * cw, ch - 1),
                        bg,
                        "unselected cell {col} background"
                    );
                }
                let accent_luma = luma(accent);
                let dark_drop = accent_luma.saturating_sub(luma(bg)) / 4;
                let dark = (0..ch)
                    .flat_map(|y| (0..cw).map(move |x| (x, y)))
                    .filter(|&(x, y)| luma(pixel(data, stride, x, y)) + dark_drop < accent_luma)
                    .count();
                assert!(
                    dark > 4,
                    "selected glyph should noticeably darken several pixels, got {dark}"
                );
            })
            .unwrap();
    }

    #[test]
    fn url_mode_draws_thin_underline_and_label_block() {
        let (mut renderer, mut term, cell) =
            setup(20, 2, 1.0, b"\x1b[?12l\x1b[?25lhttps://example.com");
        let width = u32::from(cell.0) * 20;
        let height = u32::from(cell.1) * 2;
        let (_, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert!(damage.is_empty());

        assert!(term.enter_url_mode());
        let image = draw_checked(&mut renderer, &term, width, height, Some(0..height));

        let cw = usize::from(cell.0);
        let ch = usize::from(cell.1);
        let url_color = palette::resolve(Color::Indexed(3), &term.colors);
        let label_fg = palette::resolve(Color::Indexed(0), &term.colors);
        let bg = palette::resolve(Color::Background, &term.colors);
        let stride = image.stride() as usize;
        let mut label_ink = 0usize;
        image
            .with_data(|data| {
                assert_eq!(pixel(data, stride, cw - 1, 1), url_color);
                assert_eq!(pixel(data, stride, 5 * cw + cw / 2, ch - 2), url_color);
                assert_eq!(pixel(data, stride, 5 * cw + cw / 2, ch - 1), bg);
                for y in 0..ch {
                    for x in 0..cw {
                        if pixel(data, stride, x, y) != url_color {
                            label_ink += 1;
                        }
                    }
                }
            })
            .unwrap();
        assert!(label_ink > 0, "label glyph should draw over its block");
        assert_ne!(label_fg, url_color);

        term.exit_url_mode();
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..height]);
        assert_eq!(
            surface_bytes(&image),
            fresh_surface_bytes(1.0, &term, width, height, (0, 0), false, "")
        );
    }

    #[test]
    fn url_mode_reentry_after_background_output_invalidates_incremental_redraw() {
        let (mut renderer, mut term, cell) = setup(
            20,
            2,
            1.0,
            b"\x1b[?12l\x1b[?25lhttps://one.test\r\nhttps://two.test",
        );
        let width = u32::from(cell.0) * 20;
        let height = u32::from(cell.1) * 2;
        let (_, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");

        assert!(term.enter_url_mode());
        let _ = draw_checked(&mut renderer, &term, width, height, Some(0..height));

        // Background output removes the first URL and leaves the second row's
        // text untouched, which shifts its label from 'a' to 's'.
        term.feed(b"\x1b[1;1H\x1b[2Kplain text");
        assert!(!term.url_mode_active());
        assert!(term.enter_url_mode());
        let image = draw_checked(&mut renderer, &term, width, height, Some(0..height));
        assert_eq!(
            surface_bytes(&image),
            fresh_surface_bytes(1.0, &term, width, height, (0, 0), false, "")
        );
    }

    #[test]
    fn url_mode_underlines_every_wrapped_row() {
        let (mut renderer, mut term, cell) =
            setup(10, 4, 1.0, b"\x1b[?12l\x1b[?25lhttps://abcdefghijklmnop");
        assert!(term.enter_url_mode());
        let width = u32::from(cell.0) * 10;
        let height = u32::from(cell.1) * 4;
        let (_, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        let cw = usize::from(cell.0);
        let ch = usize::from(cell.1);
        let url_color = palette::resolve(Color::Indexed(3), &term.colors);
        let stride = image.stride() as usize;
        image
            .with_data(|data| {
                for row in 0..3 {
                    assert_eq!(
                        pixel(data, stride, 2 * cw + cw / 2, row * ch + ch - 2),
                        url_color,
                        "wrapped underline row {row}"
                    );
                }
            })
            .unwrap();
    }

    #[test]
    fn zoom_scale_enlarges_cells_and_selection_fill() {
        let small_cell = Renderer::new("Monospace 12", 1.0).unwrap().cell_size();
        let (mut large, mut term, large_cell) = setup(4, 2, 2.0, b"\x1b[?25l   ");
        term.start_selection(0, 0);
        term.update_selection(2, 0);
        for (actual, base) in [(large_cell.0, small_cell.0), (large_cell.1, small_cell.1)] {
            let ratio = f64::from(actual) / f64::from(base);
            assert!(
                ratio > 1.5 && ratio < 2.5,
                "zoom ratio {ratio} for {actual}/{base}"
            );
        }
        let width = u32::from(large_cell.0) * 4;
        let height = u32::from(large_cell.1) * 2;
        let accent = term.accent;
        let bg = palette::resolve(Color::Background, &term.colors);
        let (_, surface) = draw_frame(&mut large, &term, width, height, (0, 0), false, "");
        let stride = surface.stride() as usize;
        let selected_width = usize::from(large_cell.0) * 3;
        let selected_height = usize::from(large_cell.1);
        let width_px = width as usize;
        let height_px = height as usize;
        surface
            .with_data(|data| {
                for y in 0..height_px {
                    for x in 0..width_px {
                        let expected = if x < selected_width && y < selected_height {
                            accent
                        } else {
                            bg
                        };
                        assert_eq!(
                            pixel(data, stride, x, y),
                            expected,
                            "pixel at ({x}, {y}) outside first-row selection"
                        );
                    }
                }
            })
            .unwrap();
    }

    #[test]
    fn unchanged_frames_report_no_damage_and_keep_pixels() {
        let (mut renderer, term, cell) = setup(5, 2, 1.0, b"\x1b[?12l\x1b[?25lABC");
        let width = u32::from(cell.0) * 5 + 6;
        let height = u32::from(cell.1) * 2 + 8;
        let origin = (3, 4);
        let (damage, first) = draw_frame(&mut renderer, &term, width, height, origin, false, "");
        assert_eq!(damage, vec![0..height]);
        let before = surface_bytes(&first);

        let (damage, second) = draw_frame(&mut renderer, &term, width, height, origin, false, "");
        assert!(damage.is_empty(), "unchanged frame damaged: {damage:?}");
        assert_eq!(before, surface_bytes(&second));
    }

    #[test]
    fn single_row_change_damages_only_that_row() {
        let (mut renderer, mut term, cell) = setup(5, 3, 1.0, b"\x1b[?12l\x1b[?25lABC");
        let width = u32::from(cell.0) * 5 + 6;
        let height = u32::from(cell.1) * 3 + 8;
        let origin = (3, 4);
        let (damage, first) = draw_frame(&mut renderer, &term, width, height, origin, false, "");
        assert_eq!(damage, vec![0..height]);
        let before = surface_bytes(&first);

        term.feed(b"\x1b[2;1HX");
        let (damage, second) = draw_frame(&mut renderer, &term, width, height, origin, false, "");
        let row_top = origin.1 + u32::from(cell.1);
        let row_bottom = row_top + u32::from(cell.1);
        assert_eq!(damage, vec![row_top..row_bottom]);

        let after = surface_bytes(&second);
        let stride = first.stride() as usize;
        let row_top = row_top as usize;
        let row_bottom = row_bottom as usize;
        let changed = before[row_top * stride..row_bottom * stride]
            != after[row_top * stride..row_bottom * stride];
        assert!(changed, "damaged row should change pixels");
        for y in 0..height as usize {
            if y >= row_top && y < row_bottom {
                continue;
            }
            let start = y * stride;
            let end = start + stride;
            assert_eq!(
                &before[start..end],
                &after[start..end],
                "row {y} outside damage changed"
            );
        }
    }

    #[test]
    fn selected_powerline_tiles_match_fresh_renderer() {
        for scale in [1.0, 1.1, 1.25, 1.5, 2.0] {
            let (mut renderer, mut term, cell) = setup(
                4,
                1,
                scale,
                "\x1b[?12l\x1b[?25l\x1b[38;2;18;154;212m\u{e0b4}\u{e0b6}".as_bytes(),
            );
            term.start_selection(0, 0);
            term.update_selection(1, 0);
            let width = u32::from(cell.0) * 4;
            let height = u32::from(cell.1);
            let (damage, image) =
                draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
            assert_eq!(damage, vec![0..height]);
            assert_eq!(
                surface_bytes(&image),
                fresh_surface_bytes(scale, &term, width, height, (0, 0), false, "")
            );
            let selected_fg = palette::resolve(Color::Background, &term.colors);
            assert_eq!(pixel_at(&image, 0, usize::from(cell.1) / 2), selected_fg);
        }
    }

    #[test]
    fn powerline_tile_previous_cell_guard() {
        let (renderer, term, _) =
            setup(4, 1, 1.0, "\x1b[?12l\x1b[?25lA \u{e0b4}\u{2502}".as_bytes());
        let cells = &term.row(0).cells;
        assert!(renderer.previous_cell_safe(cells, 0));
        assert!(!renderer.previous_cell_safe(cells, 1));
        assert!(renderer.previous_cell_safe(cells, 2));
        assert!(renderer.previous_cell_safe(cells, 3));
    }

    #[test]
    fn selection_change_damages_selected_rows_only() {
        let (mut renderer, mut term, cell) = setup(5, 2, 1.0, b"\x1b[?12l\x1b[?25lAAAA");
        let width = u32::from(cell.0) * 5;
        let height = u32::from(cell.1) * 2;
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..height]);

        term.start_selection(0, 0);
        term.update_selection(1, 0);
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        let row_height = u32::from(cell.1);
        assert_eq!(damage, vec![0..row_height]);
        let accent = term.accent;
        let bg = palette::resolve(Color::Background, &term.colors);
        let cw = usize::from(cell.0);
        let ch = usize::from(cell.1);
        assert_eq!(pixel_at(&image, 0, ch - 1), accent);
        assert_eq!(pixel_at(&image, 3 * cw, ch - 1), bg);
    }

    #[test]
    fn cursor_moves_redraw_old_and_new_rows_without_residue() {
        let (mut renderer, mut term, cell) = setup(4, 3, 1.0, b"\x1b[?12l");
        renderer.configure(CursorConfig {
            trail_duration: 0,
            ..CursorConfig::default()
        });
        let cw = usize::from(cell.0);
        let ch = usize::from(cell.1);
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 3;
        let cursor_color = palette::resolve(Color::Cursor, &term.colors);
        let bg = palette::resolve(Color::Background, &term.colors);

        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), true, "");
        assert_eq!(damage, vec![0..height]);
        assert_eq!(pixel_at(&image, 0, ch / 2), cursor_color);

        term.feed(b"\x1b[1;3H");
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), true, "");
        assert_eq!(damage, vec![0..u32::from(cell.1)]);
        assert_eq!(pixel_at(&image, 0, ch / 2), bg, "old cursor residue");
        assert_eq!(pixel_at(&image, 2 * cw, ch / 2), cursor_color);

        term.feed(b"\x1b[3;1H");
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), true, "");
        let row_height = u32::from(cell.1);
        assert_eq!(damage, vec![0..row_height, 2 * row_height..3 * row_height]);
        assert_eq!(pixel_at(&image, 2 * cw, ch / 2), bg);
        assert_eq!(pixel_at(&image, 0, 2 * ch + ch / 2), cursor_color);

        let (mut fresh, fresh_term, _) = setup(4, 3, 1.0, b"\x1b[?12l\x1b[3;1H");
        fresh.configure(CursorConfig {
            trail_duration: 0,
            ..CursorConfig::default()
        });
        let (_, fresh_image) = draw_frame(&mut fresh, &fresh_term, width, height, (0, 0), true, "");
        assert_eq!(surface_bytes(&image), surface_bytes(&fresh_image));

        term.feed(b"\x1b[?25l");
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), true, "");
        assert_eq!(damage, vec![2 * row_height..3 * row_height]);
        assert_eq!(pixel_at(&image, 0, 2 * ch + ch / 2), bg);
    }

    #[test]
    fn preedit_changes_invalidate_old_and_new_rows() {
        let (mut renderer, term, cell) = setup(4, 2, 1.0, b"\x1b[?12l");
        renderer.configure(CursorConfig {
            trail_duration: 0,
            ..CursorConfig::default()
        });
        let cw = usize::from(cell.0);
        let ch = usize::from(cell.1);
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 2;
        let row_height = u32::from(cell.1);
        let fg = palette::resolve(Color::Foreground, &term.colors);

        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), true, "");
        assert_eq!(damage, vec![0..height]);

        let (damage, preedit) =
            draw_frame(&mut renderer, &term, width, height, (0, 0), true, "abcdef");
        assert_eq!(damage, vec![0..row_height]);
        let fg_pixels = color_count(&preedit, width as usize, ch, fg);
        assert!(fg_pixels > cw * ch / 2, "preedit background missing");

        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), true, "abcdef");
        assert!(damage.is_empty(), "unchanged preedit damaged: {damage:?}");

        let (damage, cleared) = draw_frame(&mut renderer, &term, width, height, (0, 0), true, "");
        assert_eq!(damage, vec![0..row_height]);
        assert_eq!(color_count(&cleared, width as usize, ch, fg), 0);
    }

    #[test]
    fn ime_preedit_anchor_ignores_hidden_cursor_and_scrollback() {
        let (mut renderer, mut term, cell) =
            setup(4, 2, 1.0, b"\x1b[?12l\x1b[?25laa\r\naa\r\naa\x1b[1;1H");
        renderer.configure(CursorConfig {
            trail_duration: 0,
            ..CursorConfig::default()
        });
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 2;
        let row_height = u32::from(cell.1);
        let preedit = "XY";
        assert_eq!(term.cursor(), None);
        assert_eq!(term.ime_anchor(), Some((0, 0)));

        let (damage, image) =
            draw_frame(&mut renderer, &term, width, height, (0, 0), true, preedit);
        assert_eq!(damage, vec![0..height]);
        let initial = surface_bytes(&image);
        assert_eq!(
            initial,
            fresh_surface_bytes(1.0, &term, width, height, (0, 0), true, preedit)
        );
        assert_ne!(
            initial,
            fresh_surface_bytes(1.0, &term, width, height, (0, 0), true, "")
        );

        term.scroll(1);
        assert_eq!(term.view(), 1);
        // Raw cursor row 0 + view 1 is still inside the two-row viewport.
        assert_eq!(term.ime_anchor(), None);
        let (damage, image) =
            draw_frame(&mut renderer, &term, width, height, (0, 0), true, preedit);
        assert_eq!(damage, vec![0..row_height]);
        let scrolled = surface_bytes(&image);
        assert_eq!(
            scrolled,
            fresh_surface_bytes(1.0, &term, width, height, (0, 0), true, preedit)
        );
        assert_eq!(
            scrolled,
            fresh_surface_bytes(1.0, &term, width, height, (0, 0), true, "")
        );
        assert_ne!(scrolled, initial);

        term.scroll(-1);
        assert_eq!(term.ime_anchor(), Some((0, 0)));
        let (damage, image) =
            draw_frame(&mut renderer, &term, width, height, (0, 0), true, preedit);
        assert_eq!(damage, vec![0..row_height]);
        let restored = surface_bytes(&image);
        assert_eq!(restored, initial);
        assert_eq!(
            restored,
            fresh_surface_bytes(1.0, &term, width, height, (0, 0), true, preedit)
        );
    }

    #[test]
    fn sgr_blink_toggles_damage_and_next_frame() {
        let (mut renderer, term, cell) = setup(4, 1, 1.0, b"\x1b[?12l\x1b[?25l\x1b[5mX");
        renderer.configure(CursorConfig {
            blink_rate: 50,
            trail_duration: 0,
            ..CursorConfig::default()
        });
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1);
        let (damage, first) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..height]);
        let first_bytes = surface_bytes(&first);
        let deadline = renderer.next_frame().expect("blink deadline");
        let now = std::time::Instant::now();
        if deadline > now {
            std::thread::sleep(deadline - now + Duration::from_millis(2));
        }

        let (damage, second) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..height]);
        assert_ne!(first_bytes, surface_bytes(&second));
        assert!(renderer.next_frame().is_some());
    }

    #[test]
    fn palette_and_size_changes_force_full_redraw() {
        let (mut renderer, mut term, cell) = setup(4, 2, 1.0, b"\x1b[?12l\x1b[?25lA");
        let width = u32::from(cell.0) * 4 + 2;
        let height = u32::from(cell.1) * 2 + 2;
        let origin = (1, 1);
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, origin, false, "");
        assert_eq!(damage, vec![0..height]);

        term.colors[257] = Some(0x10_20_30);
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, origin, false, "");
        assert_eq!(damage, vec![0..height]);
        assert_eq!(pixel_at(&image, 0, 0), 0x10_20_30);

        term.resize(WindowSize {
            num_cols: 3,
            num_lines: 2,
            cell_width: cell.0,
            cell_height: cell.1,
        });
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, origin, false, "");
        assert_eq!(damage, vec![0..height]);

        let (damage, _) = draw_frame(&mut renderer, &term, width + 1, height, origin, false, "");
        assert_eq!(damage, vec![0..height]);
    }

    #[test]
    fn full_and_incremental_frames_match_pixels() {
        let (mut incremental, mut incremental_term, cell) =
            setup(5, 2, 1.0, b"\x1b[?12l\x1b[?25lABC");
        let (mut full, full_term, _) = setup(5, 2, 1.0, b"\x1b[?12l\x1b[?25lXYZ");
        let width = u32::from(cell.0) * 5 + 4;
        let height = u32::from(cell.1) * 2 + 6;
        let origin = (2, 3);

        let (damage, _) = draw_frame(
            &mut incremental,
            &incremental_term,
            width,
            height,
            origin,
            false,
            "",
        );
        assert_eq!(damage, vec![0..height]);

        incremental_term.feed(b"\x1b[1;1HXYZ");
        let (damage, incremental_image) = draw_frame(
            &mut incremental,
            &incremental_term,
            width,
            height,
            origin,
            false,
            "",
        );
        let row_height = u32::from(cell.1);
        assert_eq!(damage, vec![origin.1..origin.1 + row_height]);

        let (_, full_image) = draw_frame(&mut full, &full_term, width, height, origin, false, "");
        assert_eq!(
            surface_bytes(&incremental_image),
            surface_bytes(&full_image)
        );
    }

    #[test]
    fn cursor_osc_color_change_and_reset_repaint() {
        let (mut renderer, mut term, cell) = setup(4, 2, 1.0, b"\x1b[?12l");
        renderer.configure(CursorConfig {
            trail_duration: 0,
            ..CursorConfig::default()
        });
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 2;
        let ch = usize::from(cell.1);
        let default_cursor = palette::resolve(Color::Cursor, &term.colors);

        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), true, "");
        assert_eq!(damage, vec![0..height]);
        assert_eq!(pixel_at(&image, 0, ch / 2), default_cursor);

        term.feed(b"\x1b]12;#ff0080\x07");
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), true, "");
        assert_eq!(damage, vec![0..height]);
        assert_eq!(pixel_at(&image, 0, ch / 2), 0xff_0080);

        term.feed(b"\x1b]112\x07");
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), true, "");
        assert_eq!(damage, vec![0..height]);
        assert_eq!(
            pixel_at(&image, 0, ch / 2),
            palette::resolve(Color::Cursor, &term.colors)
        );
    }

    #[test]
    fn graphics_appearance_and_disappearance_force_full_redraw() {
        let (mut renderer, mut term, cell) = setup(4, 2, 1.0, b"\x1b[?12l\x1b[?25l");
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 2;
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..height]);
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert!(damage.is_empty());

        term.feed(b"\x1b_Ga=T,f=24,i=42,s=1,v=1,C=1;/wAA\x1b\\");
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..height]);
        assert_eq!(pixel_at(&image, 0, 0), 0xff_0000);

        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert!(
            damage.is_empty(),
            "static image should not damage the frame: {damage:?}"
        );
        assert_eq!(pixel_at(&image, 0, 0), 0xff_0000);

        term.feed(b"\x1b_Ga=d,d=I,i=42\x1b\\");
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..height]);
        assert_eq!(
            pixel_at(&image, 0, 0),
            palette::resolve(Color::Background, &term.colors)
        );

        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert!(damage.is_empty());
    }

    #[test]
    fn scroll_reuses_shifted_rows_and_matches_fresh() {
        let scale = 1.25;
        let (mut renderer, mut term, cell) = setup(
            8,
            8,
            scale,
            b"\x1b[?12l\x1b[?25l0\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7",
        );
        let width = u32::from(cell.0) * 8 + 4;
        let height = u32::from(cell.1) * 8 + 6;
        let origin = (2, 3);
        let row_height = u32::from(cell.1);
        let (damage, _) = draw_bytes(&mut renderer, &term, width, height, origin, false, "");
        assert_eq!(damage, vec![0..height]);

        term.feed(b"\n\n");
        let (damage, bytes) = draw_bytes(&mut renderer, &term, width, height, origin, false, "");
        assert_eq!(renderer.scroll_reuse, Some(2));
        assert_eq!(damage, vec![origin.1..origin.1 + 8 * row_height]);
        assert_eq!(
            bytes,
            fresh_surface_bytes(scale, &term, width, height, origin, false, "")
        );

        let (damage, _) = draw_bytes(&mut renderer, &term, width, height, origin, false, "");
        assert_eq!(renderer.scroll_reuse, None);
        assert!(damage.is_empty());
    }

    #[test]
    fn repeated_blank_rows_scroll_without_copy_or_damage() {
        let (mut renderer, mut term, cell) = setup(6, 4, 1.0, b"\x1b[?12l\x1b[?25l");
        let width = u32::from(cell.0) * 6;
        let height = u32::from(cell.1) * 4;
        let (_, before) = draw_bytes(&mut renderer, &term, width, height, (0, 0), false, "");
        let first_stamp = term.row_stamp(0);

        term.feed(b"\x1b[4;1H\n");
        assert_ne!(term.row_stamp(0), first_stamp);
        let (damage, after) = draw_bytes(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(renderer.scroll_reuse, None);
        assert!(damage.is_empty());
        assert_eq!(after, before);
    }

    #[test]
    fn scroll_reuse_redraws_cursor_rows_and_matches_fresh() {
        let (mut renderer, mut term, cell) =
            setup(8, 6, 1.0, b"\x1b[?12l0\r\n1\r\n2\r\n3\r\n4\r\n5");
        let cursor = CursorConfig {
            trail_duration: 0,
            ..CursorConfig::default()
        };
        renderer.configure(cursor);
        let width = u32::from(cell.0) * 8;
        let height = u32::from(cell.1) * 6;
        let row_height = u32::from(cell.1);
        let (_, _) = draw_bytes(&mut renderer, &term, width, height, (0, 0), true, "");

        term.feed(b"\n");
        let (damage, bytes) = draw_bytes(&mut renderer, &term, width, height, (0, 0), true, "");
        assert_eq!(renderer.scroll_reuse, Some(1));
        assert_eq!(damage, vec![0..6 * row_height]);

        let mut fresh = Renderer::new("Monospace 12", 1.0).unwrap();
        fresh.configure(cursor);
        let (_, fresh_bytes) = draw_bytes(&mut fresh, &term, width, height, (0, 0), true, "");
        assert_eq!(bytes, fresh_bytes);
    }

    #[test]
    fn synchronized_chunks_redraw_without_cursor_trail() {
        let (mut renderer, mut term, cell) = setup(
            8,
            6,
            1.0,
            b"\x1b[?1049h\x1b[?12lone\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\x1b[6;1H",
        );
        let width = u32::from(cell.0) * 8;
        let height = u32::from(cell.1) * 6;
        let ch = usize::from(cell.1);
        let cursor_color = palette::resolve(Color::Cursor, &term.colors);
        let (_, before) = draw_bytes(&mut renderer, &term, width, height, (0, 0), true, "");
        assert_eq!(term.cursor(), Some((0, 5)));
        assert!(!renderer.frame.as_ref().unwrap().has_trail());

        // xh rewrites scrolled rows before returning to the input prompt.
        term.feed(b"\x1b[?2026h\x1b[1;1Htwo\x1b[K\x1b[2;1Hthree");
        assert!(term.sync_deadline().is_some());
        term.feed(b"\x1b[3;1Hfour\x1b[K\x1b[4;1Hfive\x1b[5;1Hsix\x1b[K");
        assert!(term.sync_deadline().is_some());
        term.feed(b"\x1b[6;1H\x1b[?25h\x1b[?2026l");
        assert!(term.sync_deadline().is_none());

        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), true, "");
        assert!(!damage.is_empty());
        assert!(!renderer.frame.as_ref().unwrap().has_trail());
        assert!(renderer.next_frame().is_none());
        assert_eq!(term.cursor(), Some((0, 5)));
        assert_eq!(pixel_at(&image, 0, 5 * ch + ch / 2), cursor_color);
        assert_ne!(surface_bytes(&image), before);
        assert_eq!(
            surface_bytes(&image),
            fresh_surface_bytes(1.0, &term, width, height, (0, 0), true, "")
        );
    }

    #[test]
    fn scroll_reuse_falls_back_when_surface_is_cloned() {
        let (mut renderer, mut term, cell) =
            setup(8, 6, 1.0, b"\x1b[?12l\x1b[?25lA\r\nB\r\nC\r\nD\r\nE\r\nF");
        let width = u32::from(cell.0) * 8;
        let height = u32::from(cell.1) * 6;
        let (_, held) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");

        term.feed(b"\n");
        let (_, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(renderer.scroll_reuse, None);
        assert_eq!(
            surface_bytes(&image),
            fresh_surface_bytes(1.0, &term, width, height, (0, 0), false, "")
        );
        drop(held);
    }

    #[test]
    fn scroll_reuse_is_disabled_for_restricted_states() {
        let (mut renderer, mut term, cell) =
            setup(6, 4, 1.0, b"\x1b[?12l\x1b[?25lA\r\nB\r\nC\r\nD");
        let width = u32::from(cell.0) * 6;
        let height = u32::from(cell.1) * 4;
        draw_bytes(&mut renderer, &term, width, height, (0, 0), false, "");
        term.feed(b"\n");
        term.start_selection(0, 0);
        draw_bytes(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(renderer.scroll_reuse, None);

        let (mut renderer, mut term, cell) =
            setup(6, 4, 1.0, b"\x1b[?12l\x1b[?25lA\r\nB\r\nC\r\nD");
        let width = u32::from(cell.0) * 6;
        let height = u32::from(cell.1) * 4;
        draw_bytes(&mut renderer, &term, width, height, (0, 0), false, "");
        term.feed(b"\n");
        draw_bytes(&mut renderer, &term, width, height, (0, 0), false, "x");
        assert_eq!(renderer.scroll_reuse, None);

        let (mut renderer, mut term, cell) =
            setup(6, 4, 1.0, b"\x1b[?12l\x1b[?25l\x1b[5mA\r\nB\r\nC\r\nD");
        let width = u32::from(cell.0) * 6;
        let height = u32::from(cell.1) * 4;
        draw_bytes(&mut renderer, &term, width, height, (0, 0), false, "");
        term.feed(b"\n");
        draw_bytes(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(renderer.scroll_reuse, None);

        let (mut renderer, mut term, cell) =
            setup(6, 4, 1.0, b"\x1b[?12l\x1b[?25l\x1b[?1049hA\r\nB\r\nC\r\nD");
        let width = u32::from(cell.0) * 6;
        let height = u32::from(cell.1) * 4;
        draw_bytes(&mut renderer, &term, width, height, (0, 0), false, "");
        term.feed(b"\n");
        draw_bytes(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(renderer.scroll_reuse, None);
    }

    #[test]
    fn history_rows_compare_without_stamps_and_skip_unchanged() {
        let (mut renderer, mut term, cell) = setup(5, 3, 1.0, b"\x1b[?12l\x1b[?25l");
        term.feed(b"0\r\n1\r\n2\r\n3");
        let width = u32::from(cell.0) * 5;
        let height = u32::from(cell.1) * 3;
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..height]);

        term.scroll(1);
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert!(!damage.is_empty(), "scrolling should redraw changed rows");
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert!(
            damage.is_empty(),
            "unchanged history view damaged: {damage:?}"
        );

        term.scroll(-1);
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert!(!damage.is_empty());
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert!(damage.is_empty());
    }

    #[test]
    fn selection_bounds_invalidate_only_changed_rows() {
        let (mut renderer, mut term, cell) =
            setup(5, 3, 1.0, b"\x1b[?12l\x1b[?25lAAAA\r\nBBBB\r\nCCCC");
        let width = u32::from(cell.0) * 5;
        let height = u32::from(cell.1) * 3;
        let row_height = u32::from(cell.1);
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..height]);

        term.start_selection(0, 0);
        term.update_selection(4, 1);
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..2 * row_height]);

        // Reversing drag endpoints selects the same cells: no damage.
        term.start_selection(4, 1);
        term.update_selection(0, 0);
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert!(damage.is_empty(), "unchanged selection damaged: {damage:?}");

        // Shrinking to the first row only repaints the deselected row.
        term.start_selection(0, 0);
        term.update_selection(4, 0);
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![row_height..2 * row_height]);

        term.clear_selection();
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..row_height]);
    }

    #[test]
    fn scrolled_selection_clips_bounds_and_matches_fresh() {
        let scale = 1.1;
        let input = concat!(
            "\x1b[?12l\x1b[?25l",
            "abcdefgh\r\nabcdefgh\r\nabcdefgh\r\nabcdefgh\r\n",
            "abcdefgh\r\nabcdefgh\r\nabcdefgh\r\nabcdefgh\r\nabcdefgh",
        );
        let (mut renderer, mut term, cell) = setup(8, 4, scale, input.as_bytes());
        let width = u32::from(cell.0) * 8;
        let height = u32::from(cell.1) * 4;
        let row_height = u32::from(cell.1);
        let (damage, _) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..height]);

        term.start_selection(2, 3);
        term.update_selection(3, 3);
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert!(!damage.is_empty());
        assert_eq!(
            surface_bytes(&image),
            fresh_surface_bytes(scale, &term, width, height, (0, 0), false, "")
        );

        assert!(term.scroll_selection(1, 1, 0));
        assert_eq!(term.view(), 1);
        assert_eq!(term.selection_bounds(), Some((1, 0, 7, 3)));
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert!(!damage.is_empty());
        assert_eq!(
            surface_bytes(&image),
            fresh_surface_bytes(scale, &term, width, height, (0, 0), false, "")
        );

        assert!(term.scroll_selection(-1, 2, 3));
        assert_eq!(term.view(), 0);
        assert_eq!(term.selection_bounds(), Some((2, 3, 2, 3)));
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert!(!damage.is_empty());
        assert_eq!(
            surface_bytes(&image),
            fresh_surface_bytes(scale, &term, width, height, (0, 0), false, "")
        );

        term.clear_selection();
        assert_eq!(term.selection_bounds(), None);
        let (damage, image) = draw_frame(&mut renderer, &term, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![3 * row_height..height]);
        assert_eq!(
            surface_bytes(&image),
            fresh_surface_bytes(scale, &term, width, height, (0, 0), false, "")
        );
    }

    #[test]
    fn styled_combining_wide_incremental_matches_full() {
        let scale = 1.25;
        let (mut incremental, mut incremental_term, cell) =
            setup(6, 2, scale, b"\x1b[?12l\x1b[?25lseed");
        let (mut full, mut full_term, _) = setup(6, 2, scale, b"\x1b[?12l\x1b[?25l");
        let width = u32::from(cell.0) * 6;
        let height = u32::from(cell.1) * 2;
        let (damage, _) = draw_frame(
            &mut incremental,
            &incremental_term,
            width,
            height,
            (0, 0),
            false,
            "",
        );
        assert_eq!(damage, vec![0..height]);

        let final_text =
            "\x1b[1;3;4;58:2::255:128:64mA\x1b[0me\u{301}\x1b[48;2;20;30;40m\x1b[4m中\x1b[0mZ";
        incremental_term.feed(b"\x1b[2K\x1b[1;1H");
        incremental_term.feed(final_text.as_bytes());
        full_term.feed(final_text.as_bytes());
        incremental_term.start_selection(1, 0);
        incremental_term.update_selection(3, 0);
        full_term.start_selection(1, 0);
        full_term.update_selection(3, 0);

        let (damage, incremental_image) = draw_frame(
            &mut incremental,
            &incremental_term,
            width,
            height,
            (0, 0),
            false,
            "",
        );
        assert_eq!(damage, vec![0..u32::from(cell.1)]);
        let (_, full_image) = draw_frame(&mut full, &full_term, width, height, (0, 0), false, "");
        assert_eq!(
            surface_bytes(&incremental_image),
            surface_bytes(&full_image)
        );
    }

    #[test]
    fn renderer_does_not_reuse_rows_across_terminals() {
        let (mut renderer, term_a, cell) = setup(4, 2, 1.0, b"\x1b[?12l\x1b[?25lAAAA");
        let (_, term_b, _) = setup(4, 2, 1.0, b"\x1b[?12l\x1b[?25lBBBB");
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 2;
        let (damage, _) = draw_frame(&mut renderer, &term_a, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..height]);

        let (damage, image) = draw_frame(&mut renderer, &term_b, width, height, (0, 0), false, "");
        assert_eq!(damage, vec![0..u32::from(cell.1)]);

        let (mut fresh, fresh_term, _) = setup(4, 2, 1.0, b"\x1b[?12l\x1b[?25lBBBB");
        let (_, fresh_image) =
            draw_frame(&mut fresh, &fresh_term, width, height, (0, 0), false, "");
        assert_eq!(surface_bytes(&image), surface_bytes(&fresh_image));
    }

    #[test]
    fn graphics_edits_inside_and_outside_image_match_fresh_renderer() {
        let (mut renderer, mut term, cell) = setup(
            4,
            3,
            1.0,
            b"\x1b[?12l\x1b[?25lAAAA\r\nBBBB\r\nCCCC\x1b[1;1H",
        );
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 3;
        let row = u32::from(cell.1);
        place_image(
            &mut term,
            (1, 1),
            42,
            (cell.0 * 2, cell.1 * 2),
            [255, 0, 0],
            "z=0,C=1",
        );
        place_image(&mut term, (1, 4), 43, cell, [0, 255, 0], "z=-1,C=1");
        place_image(
            &mut term,
            (2, 4),
            44,
            cell,
            [0, 0, 255],
            "z=-1073741825,C=1",
        );
        assert!(!term.graphics().scaled_intersects(
            term.size,
            0,
            &[0, 1],
            &VirtualLayout::default()
        ));

        let image = draw_checked(&mut renderer, &term, width, height, Some(0..height));
        assert_eq!(pixel_at(&image, 0, 0), 0xff_0000);
        let image = draw_checked(&mut renderer, &term, width, height, None);
        assert_eq!(pixel_at(&image, 0, 0), 0xff_0000);

        term.feed(b"\x1b[3;3HZ");
        draw_checked(&mut renderer, &term, width, height, Some(2 * row..height));
        term.feed(b"\x1b[1;4HY");
        draw_checked(&mut renderer, &term, width, height, Some(0..row));
        term.feed(b"\x1b[1;1HX");
        let image = draw_checked(&mut renderer, &term, width, height, Some(0..row));
        assert_eq!(pixel_at(&image, 0, 0), 0xff_0000);
        term.feed(b"\x1b[2;4HW");
        draw_checked(&mut renderer, &term, width, height, Some(row..2 * row));

        term.reverse = true;
        draw_checked(&mut renderer, &term, width, height, Some(0..height));
        draw_checked(&mut renderer, &term, width, height, None);
    }

    #[test]
    fn graphics_replace_delete_and_alternate_match_fresh_renderer() {
        let (mut renderer, mut term, cell) =
            setup(4, 2, 1.0, b"\x1b[?12l\x1b[?25lAAAA\r\nBBBB\x1b[1;1H");
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 2;
        let full = || Some(0..height);
        place_image(&mut term, (1, 1), 42, cell, [255, 0, 0], "C=1");
        let image = draw_checked(&mut renderer, &term, width, height, full());
        assert_eq!(pixel_at(&image, 0, 0), 0xff_0000);
        draw_checked(&mut renderer, &term, width, height, None);

        place_image(&mut term, (1, 1), 42, cell, [0, 255, 0], "C=1");
        let image = draw_checked(&mut renderer, &term, width, height, full());
        assert_eq!(pixel_at(&image, 0, 0), 0x0000_ff00);
        draw_checked(&mut renderer, &term, width, height, None);

        term.feed(b"\x1b_Ga=d,d=I,i=42\x1b\\");
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);

        place_image(&mut term, (1, 1), 42, cell, [255, 0, 0], "C=1");
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);

        term.feed(b"\x1b[?1049h");
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);

        place_image(&mut term, (1, 1), 7, cell, [0, 255, 0], "C=1");
        let image = draw_checked(&mut renderer, &term, width, height, full());
        assert_eq!(pixel_at(&image, 0, 0), 0x0000_ff00);
        draw_checked(&mut renderer, &term, width, height, None);

        term.feed(b"\x1b[?1049l");
        let image = draw_checked(&mut renderer, &term, width, height, full());
        assert_eq!(pixel_at(&image, 0, 0), 0xff_0000);
        draw_checked(&mut renderer, &term, width, height, None);
    }

    #[test]
    fn graphics_history_view_changes_force_full_redraw() {
        let (mut renderer, mut term, cell) = setup(
            4,
            3,
            1.0,
            b"\x1b[?12l\x1b[?25l0\r\n1\r\n2\r\n3\r\n4\x1b[1;1H",
        );
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 3;
        let full = || Some(0..height);
        place_image(&mut term, (1, 1), 42, cell, [255, 0, 0], "C=1");
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);

        let view = term.view();
        term.scroll(1);
        assert_ne!(term.view(), view);
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);

        term.scroll(-1);
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);
    }

    #[test]
    #[ignore = "manual graphics repaint benchmark"]
    fn graphics_bottom_row_benchmark() {
        for (name, command) in [
            (
                "scaled",
                "\x1b_Ga=T,i=42,c=8,r=4,s=1,v=1,f=24,C=1;/wAA\x1b\\",
            ),
            (
                "virtual",
                "\x1b_Ga=T,i=42,p=6,U=1,c=8,r=4,s=1,v=1,f=24,C=1;/wAA\x1b\\",
            ),
        ] {
            let (mut renderer, mut term, cell) = setup(120, 36, 1.0, b"\x1b[?12l\x1b[?25l");
            let width = 120 * u32::from(cell.0);
            let height = 36 * u32::from(cell.1);
            term.feed(command.as_bytes());
            renderer
                .draw(&term, width, height, (0, 0), false, "")
                .unwrap();
            let start = Instant::now();
            let mut pixels = 0u64;
            for i in 0..500 {
                term.feed(if i % 2 == 0 {
                    b"\x1b[36;1HX"
                } else {
                    b"\x1b[36;1HY"
                });
                renderer
                    .draw(&term, width, height, (0, 0), false, "")
                    .unwrap();
                pixels += renderer
                    .damage()
                    .iter()
                    .map(|r| u64::from(r.end - r.start))
                    .sum::<u64>();
            }
            eprintln!(
                "{name}: {:?} for 500 edits, {} rows/frame",
                start.elapsed(),
                pixels / u64::from(cell.1) / 500
            );
        }
    }

    #[test]
    fn virtual_graphics_reuse_layout_until_placeholders_change() {
        let (mut renderer, mut term, cell) = setup(4, 2, 1.0, b"\x1b[?12l\x1b[?25l");
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 2;
        let full = || Some(0..height);
        term.feed(b"\x1b_Ga=T,i=42,p=6,U=1,c=2,r=1,s=1,v=1,f=24,C=1;/wAA\x1b\\");
        term.feed("\x1b[38;5;42;58;5;6m\u{10eeee}\u{305}\u{10eeee}".as_bytes());
        term.feed(b"\x1b_Ga=T,i=7,p=1,P=42,Q=6,H=1,z=1,s=1,v=1,f=24,c=1,r=1,C=1;AP8A\x1b\\");
        assert!(term.graphics().has_placeholder_dependency());

        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);
        term.feed(b"\x1b[2;1HZ");
        draw_checked(
            &mut renderer,
            &term,
            width,
            height,
            Some(height / 2..height),
        );
        // This row also intersects a scaled child anchored to the template.
        term.feed(b"\x1b[1;4HW");
        draw_checked(&mut renderer, &term, width, height, full());
        term.feed(b"\x1b[1;1H\x1b[2K");
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);
        term.feed("\x1b[38;5;42;58;5;6m\u{10eeee}\u{305}".as_bytes());
        draw_checked(&mut renderer, &term, width, height, full());
    }

    #[test]
    fn graphics_scroll_and_clear_force_full_redraw() {
        let (mut renderer, mut term, cell) =
            setup(4, 2, 1.0, b"\x1b[?12l\x1b[?25lAAAA\r\nBBBB\x1b[2;1H");
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 2;
        let full = || Some(0..height);
        place_image(&mut term, (2, 1), 42, cell, [255, 0, 0], "C=1");
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);

        term.feed(b"\r\n");
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);

        term.feed(b"\x1b[2J");
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);
    }

    #[test]
    fn graphics_animation_tick_forces_full_redraw() {
        let (mut renderer, mut term, cell) =
            setup(4, 2, 1.0, b"\x1b[?12l\x1b[?25lAAAA\r\nBBBB\x1b[1;1H");
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 2;
        let full = || Some(0..height);
        place_image(&mut term, (1, 1), 42, cell, [255, 0, 0], "C=1");
        let green = STANDARD.encode(solid_rgb(cell.0, cell.1, [0, 255, 0]));
        let frame = format!(
            "\x1b_Ga=f,i=42,s={},v={},f=24;{green}\x1b\\",
            cell.0, cell.1
        );
        term.feed(frame.as_bytes());
        term.feed(b"\x1b_Ga=a,i=42,r=2,z=5,c=1,s=3\x1b\\");
        let image = draw_checked(&mut renderer, &term, width, height, full());
        assert_eq!(pixel_at(&image, 0, 0), 0xff_0000);
        draw_checked(&mut renderer, &term, width, height, None);

        let now = std::time::Instant::now() + Duration::from_millis(10);
        let (dirty, _) = term.graphics_mut().tick(now);
        assert!(dirty);
        let image = draw_checked(&mut renderer, &term, width, height, full());
        assert_eq!(pixel_at(&image, 0, 0), 0x0000_ff00);
        draw_checked(&mut renderer, &term, width, height, None);
    }

    #[test]
    fn edits_outside_scaled_graphics_keep_local_damage() {
        let (mut renderer, mut term, cell) = setup(6, 5, 1.0, b"\x1b[?12l\x1b[?25l");
        let width = u32::from(cell.0) * 6;
        let row = u32::from(cell.1);
        let height = row * 5;
        term.feed(b"\x1b[2;1H\x1b_Ga=T,i=42,s=1,v=1,f=24,c=2,r=2,C=1;/wAA\x1b\\");
        draw_checked(&mut renderer, &term, width, height, Some(0..height));
        for (y, damage) in [
            (1, 0..row),
            (4, 3 * row..4 * row),
            (5, 4 * row..height),
            (2, 0..height),
        ] {
            term.feed(format!("\x1b[{y};5HX").as_bytes());
            draw_checked(&mut renderer, &term, width, height, Some(damage));
        }
    }

    #[test]
    fn scaled_graphics_edit_uses_full_redraw_and_matches_fresh_renderer() {
        let (mut renderer, mut term, cell) =
            setup(4, 2, 1.0, b"\x1b[?12l\x1b[?25lAAAA\r\nBBBB\x1b[1;1H");
        let width = u32::from(cell.0) * 4;
        let height = u32::from(cell.1) * 2;
        let full = || Some(0..height);
        term.feed(b"\x1b[1;1H\x1b_Ga=T,i=42,s=1,v=1,f=24,c=2,r=2,C=1;/wAA\x1b\\");
        assert!(
            term.graphics()
                .scaled_intersects(term.size, 0, &[1], &VirtualLayout::default())
        );
        let image = draw_checked(&mut renderer, &term, width, height, full());
        assert_eq!(pixel_at(&image, 0, 0), 0xff_0000);
        draw_checked(&mut renderer, &term, width, height, None);

        term.feed(b"\x1b[2;4HZ");
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);
    }

    #[test]
    fn translucent_scaled_graphics_edit_matches_fresh_renderer() {
        let (mut renderer, mut term, cell) = setup(
            5,
            3,
            1.0,
            b"\x1b[?12l\x1b[?25lAAAAA\r\nBBBBB\r\nCCCCC\x1b[1;1H",
        );
        let width = u32::from(cell.0) * 5;
        let height = u32::from(cell.1) * 3;
        let full = || Some(0..height);
        let (sw, sh) = (5u16, 7u16);
        let mut rgba = Vec::with_capacity(usize::from(sw) * usize::from(sh) * 4);
        for y in 0..sh {
            for x in 0..sw {
                let alpha = if (x + y) % 2 == 0 { 0x80 } else { 0xc0 };
                rgba.extend_from_slice(&[
                    (u32::from(x) * 41 + u32::from(y) * 17) as u8,
                    (u32::from(x) * 23 + u32::from(y) * 37) as u8,
                    (u32::from(x) * 13 + u32::from(y) * 29) as u8,
                    alpha,
                ]);
            }
        }
        let encoded = STANDARD.encode(rgba);
        let command =
            format!("\x1b[1;1H\x1b_Ga=T,i=77,s={sw},v={sh},f=32,c=3,r=2,C=1;{encoded}\x1b\\");
        term.feed(command.as_bytes());
        assert!(
            term.graphics()
                .scaled_intersects(term.size, 0, &[1], &VirtualLayout::default())
        );
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);

        term.feed(b"\x1b[1;2HX");
        draw_checked(&mut renderer, &term, width, height, full());
        draw_checked(&mut renderer, &term, width, height, None);
    }

    #[test]
    fn borrow_next_cell_guards_content_background_decorations_and_bounds() {
        let mut term = Terminal::new(WindowSize {
            num_cols: 6,
            num_lines: 2,
            cell_width: 8,
            cell_height: 16,
        });
        term.feed("\u{26a0}\u{fe0f} \u{26a0}\u{fe0f}X\u{26a0}\u{fe0f}".as_bytes());
        let row = term.row(0);
        assert!(can_borrow_next_cell(&term, &row.cells, 0, 0, 6, false));
        assert!(!can_borrow_next_cell(&term, &row.cells, 2, 0, 6, false));
        assert!(can_borrow_next_cell(&term, &row.cells, 4, 0, 6, false));
        assert!(!can_borrow_next_cell(&term, &row.cells, 5, 0, 6, false));

        // Different background or decoration on the next blank cell blocks borrowing.
        term.feed("\x1b[2;1H\u{26a0}\u{fe0f}\x1b[41m \x1b[0m\u{26a0}\u{fe0f}\x1b[4m ".as_bytes());
        let row2 = term.row(1);
        assert!(!can_borrow_next_cell(&term, &row2.cells, 0, 1, 6, false));
        assert!(!can_borrow_next_cell(&term, &row2.cells, 2, 1, 6, false));

        // Selection mismatch on the next blank cell blocks borrowing.
        term.start_selection(0, 0);
        assert!(!can_borrow_next_cell(
            &term,
            &term.row(0).cells,
            0,
            0,
            6,
            true
        ));
        term.update_selection(1, 0);
        assert!(can_borrow_next_cell(
            &term,
            &term.row(0).cells,
            0,
            0,
            6,
            true
        ));
    }

    #[test]
    fn uniform_glyph_scale_preserves_aspect_ratio_and_borrows_blank_space() {
        let mut renderer = Renderer::new("Monospace 12", 1.0).unwrap();
        let (cw, ch) = renderer.cell_size();
        let cw_u = usize::from(cw);
        let ch_u = usize::from(ch);
        let width = (cw_u * 3) as i32;
        let height = ch_u as i32;

        let render_glyph =
            |renderer: &mut Renderer, max_width: f64| -> (usize, usize, usize, usize) {
                let surface = ImageSurface::create(Format::Rgb24, width, height).unwrap();
                let cr = Context::new(&surface).unwrap();
                cr.set_source_rgb(0.0, 0.0, 0.0);
                cr.paint().unwrap();
                cr.set_source_rgb(1.0, 1.0, 1.0);
                renderer
                    .text
                    .draw_glyph(
                        &cr,
                        "HH",
                        0.0,
                        0.0,
                        f64::from(cw),
                        max_width,
                        f64::from(ch),
                        0,
                    )
                    .unwrap();
                drop(cr);
                let stride = surface.stride() as usize;
                let mut min_x = usize::MAX;
                let mut max_x = 0usize;
                let mut min_y = usize::MAX;
                let mut max_y = 0usize;
                surface
                    .with_data(|data| {
                        for y in 0..ch_u {
                            for x in 0..(cw_u * 3) {
                                // Ignore negligible subpixel LCD FIR filter fringe (< 6% luminance).
                                if luma(pixel(data, stride, x, y)) > 16_000 {
                                    min_x = min_x.min(x);
                                    max_x = max_x.max(x);
                                    min_y = min_y.min(y);
                                    max_y = max_y.max(y);
                                }
                            }
                        }
                    })
                    .unwrap();
                (min_x, max_x, min_y, max_y)
            };

        // Without borrowing: stays strictly inside 1 cell and shrinks vertically too.
        let (min_x_1, max_x_1, min_y_1, max_y_1) = render_glyph(&mut renderer, f64::from(cw));
        assert!(
            min_x_1 <= max_x_1 && max_x_1 < cw_u,
            "cw={cw_u} ch={ch_u} bounds1=({min_x_1}..={max_x_1}, {min_y_1}..={max_y_1})"
        );

        // With borrowing: extends naturally into cell 2 at full vertical height.
        let (min_x_2, max_x_2, min_y_2, max_y_2) = render_glyph(&mut renderer, f64::from(cw) * 2.0);
        assert!(min_x_2 <= max_x_2 && max_x_2 >= cw_u && max_x_2 < cw_u * 2);
        assert!(
            (max_y_1 - min_y_1) < (max_y_2 - min_y_2),
            "shrunk glyph height {} should be smaller than unscaled height {}",
            max_y_1 - min_y_1,
            max_y_2 - min_y_2
        );
    }

    #[test]
    fn emoji_vs16_incremental_edits_match_fresh_renderer() {
        let (mut renderer, mut term, cell) = setup(
            8,
            2,
            1.0,
            "\x1b[?12l\x1b[?25l\u{26a0}\u{fe0f} \u{26a0}\u{fe0f} ".as_bytes(),
        );
        let width = u32::from(cell.0) * 8;
        let height = u32::from(cell.1) * 2;
        draw_checked(&mut renderer, &term, width, height, Some(0..height));
        draw_checked(&mut renderer, &term, width, height, None);

        // Replacing the borrowed space with an adjacent emoji or letter must match full redraw.
        term.feed("\x1b[1;2H\u{26a0}\u{fe0f}".as_bytes());
        draw_checked(
            &mut renderer,
            &term,
            width,
            height,
            Some(0..u32::from(cell.1)),
        );
        term.feed(b"\x1b[1;2H ");
        draw_checked(
            &mut renderer,
            &term,
            width,
            height,
            Some(0..u32::from(cell.1)),
        );
    }
}
