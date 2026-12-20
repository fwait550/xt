//! Wayland window, softbuffer presentation, and clipboard integration.

use std::io;
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use pangocairo::cairo::ImageSurface;
use pangocairo::pango::{self, FontDescription};
use smithay_clipboard::Clipboard;
use softbuffer::{Context, Rect, Surface};
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event_loop::ActiveEventLoop;
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
use winit::window::{CursorIcon, Fullscreen, Window, WindowAttributes};

use crate::cli::Options;
use crate::config::CursorConfig;
use crate::model::WindowSize;
use crate::render::Renderer;
use crate::terminal::Terminal;

pub type Error = Box<dyn std::error::Error>;

/// Logical pixels of padding between the grid and the window edges.
const MARGIN_LOGICAL: f64 = 8.0;
const MIN_COLS: u16 = 1;
const MAX_COLS: u16 = 2048;
const MIN_ROWS: u16 = 1;
const MAX_ROWS: u16 = 1024;
const MIN_FONT_SIZE: i32 = 5;
const MAX_FONT_SIZE: i32 = 72;
const DEFAULT_FONT_SIZE: i32 = 12;

/// A terminal window with its renderer, softbuffer surface, and clipboard.
pub struct View {
    /// Drop order is significant: `clipboard` holds a raw Wayland display
    /// pointer borrowed from the window/event loop, so it is declared first
    /// and therefore dropped before `window` and the softbuffer surface (which
    /// also keeps the window alive through cloned `Arc`s).
    clipboard: Clipboard,
    pub window: Arc<Window>,
    pub size: WindowSize,
    pub origin: (u32, u32),
    renderer: Renderer,
    surface: Surface<Arc<Window>, Arc<Window>>,
    surface_size: (u32, u32),
    base_font: FontDescription,
    base_font_size: i32,
    font_size: i32,
    scale: f64,
    cursor: CursorConfig,
    /// Renderer damage of the last presented frame, used to merge incremental
    /// updates when the back buffer's age is 2.
    last_damage: Vec<Range<u32>>,
    /// Number of upcoming presented frames that must be copied in full while
    /// softbuffer's two buffers settle after a resize or renderer rebuild.
    full_frames: u8,
    ime_area: Option<((i32, i32), (u32, u32))>,
    last_focused: Option<bool>,
}

impl View {
    /// Create the terminal window and its rendering resources.
    pub fn new(event_loop: &ActiveEventLoop, options: &Options) -> Result<Self, Error> {
        let (base_font, base_font_size) = parse_font(&options.font);
        let cols = options.cols.clamp(MIN_COLS, MAX_COLS);
        let rows = options.rows.clamp(MIN_ROWS, MAX_ROWS);

        // Measure the font at scale 1 to obtain the logical cell size used for
        // the initial window dimensions: grid + 8 logical px on each side.
        // Keep the fully configured renderer so it can be reused when the
        // window reports scale 1.0 after creation.
        let scale_one_renderer =
            build_renderer(&base_font, base_font_size, 1.0, options.config.cursor)?;
        let logical_cell = scale_one_renderer.cell_size();
        let logical_size = LogicalSize::new(
            f64::from(cols) * f64::from(logical_cell.0) + 2.0 * MARGIN_LOGICAL,
            f64::from(rows) * f64::from(logical_cell.1) + 2.0 * MARGIN_LOGICAL,
        );

        let attributes = WindowAttributes::default()
            .with_title(options.title.as_str())
            .with_inner_size(logical_size)
            .with_maximized(options.maximized && !options.fullscreen)
            .with_fullscreen(options.fullscreen.then_some(Fullscreen::Borderless(None)))
            .with_cursor(CursorIcon::Text)
            .with_name("xt", "xt");

        let window = Arc::new(event_loop.create_window(attributes)?);

        let scale = window.scale_factor();
        let renderer = if scale == 1.0 {
            scale_one_renderer
        } else {
            build_renderer(&base_font, base_font_size, scale, options.config.cursor)?
        };
        let cell = renderer.cell_size();
        if !options.maximized && !options.fullscreen {
            // Logical sizes can round down to slightly fewer physical pixels
            // than the scaled cell grid needs at fractional scales. Request the
            // exact physical size in logical units so the initial grid fits.
            request_grid_size(&window, cols, rows, cell, scale);
        }
        let (size, origin) = fit(window.inner_size(), cell, scale);

        let context = Context::new(window.clone())?;
        let surface = Surface::new(&context, window.clone())?;

        let display = match window.display_handle()?.as_raw() {
            RawDisplayHandle::Wayland(handle) => handle.display.as_ptr(),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "xt requires a Wayland display",
                )
                .into());
            }
        };
        // SAFETY: `Clipboard::new` requires the `wl_display` pointer to remain
        // valid for the lifetime of the clipboard. The display is owned by the
        // winit event loop and kept alive by the window; `clipboard` is the
        // first field of `View`, so it is dropped before `window` and the
        // softbuffer surface (which holds additional `Arc<Window>` clones).
        let clipboard = unsafe { Clipboard::new(display) };

        Ok(Self {
            clipboard,
            window,
            size,
            origin,
            renderer,
            surface,
            surface_size: (0, 0),
            base_font,
            base_font_size,
            font_size: base_font_size,
            scale,
            cursor: options.config.cursor,
            last_damage: Vec::new(),
            full_frames: 0,
            ime_area: None,
            last_focused: None,
        })
    }

    /// Update the physical window geometry and grid dimensions.
    pub fn resize(&mut self, pixels: PhysicalSize<u32>) -> Result<(), Error> {
        let (size, origin) = fit(pixels, self.renderer.cell_size(), self.scale);
        if self.size != size || self.origin != origin {
            self.ime_area = None;
        }
        self.size = size;
        self.origin = origin;
        Ok(())
    }

    /// Rebuild the renderer for a new scale factor and recompute the grid.
    pub fn rescale(&mut self, scale: f64) -> Result<(), Error> {
        let renderer = build_renderer(&self.base_font, self.font_size, scale, self.cursor)?;
        let cols = self.size.num_cols;
        let rows = self.size.num_lines;
        let cell = renderer.cell_size();
        self.scale = scale;
        self.renderer = renderer;
        self.reset_presentation();

        let pixels = self.window.inner_size();
        let (fitted, _) = fit(pixels, cell, scale);
        if fitted.num_cols != cols || fitted.num_lines != rows {
            // Preserve the grid across scale changes when rounding in the
            // physical cell metrics would otherwise add or drop a row/column.
            request_grid_size(&self.window, cols, rows, cell, scale);
        }
        let pixels = self.window.inner_size();
        self.resize(pixels)
    }

    /// Zoom the font by `delta` steps; zero resets to the configured size.
    pub fn zoom(&mut self, delta: i32) -> Result<(), Error> {
        let font_size = zoomed_font_size(self.base_font_size, self.font_size, delta);
        let renderer = build_renderer(&self.base_font, font_size, self.scale, self.cursor)?;
        self.font_size = font_size;
        self.renderer = renderer;
        self.reset_presentation();
        let pixels = self.window.inner_size();
        self.resize(pixels)
    }

    /// Next scheduled cursor blink or animation instant, if any.
    pub fn next_frame(&self) -> Option<Instant> {
        self.renderer.next_frame()
    }

    /// Render the terminal into the window and present the damaged region.
    pub fn draw(&mut self, term: &Terminal, focused: bool, preedit: &str) -> Result<(), Error> {
        let pixels = self.window.inner_size();
        let width = pixels.width.max(1);
        let height = pixels.height.max(1);
        let size_changed = self.surface_size != (width, height);
        self.update_ime_area(term, focused);

        let image = self
            .renderer
            .draw(term, width, height, self.origin, focused, preedit)?
            .clone();
        let current = normalize_damage(self.renderer.damage(), height);
        if current.is_empty() && !size_changed {
            return Ok(());
        }

        self.resize_surface(width, height)?;
        let mut buffer = self.surface.buffer_mut()?;
        let plan = plan_damage(
            buffer.age(),
            full_required(size_changed, self.full_frames),
            &self.last_damage,
            &current,
            height,
        );
        if plan.full {
            copy_xrgb8888(&image, &mut buffer, width, height)?;
        } else {
            copy_xrgb8888_rows(&image, &mut buffer, width, height, &plan.rows)?;
        }
        let rects = damage_rects(&plan.rows, width, height);
        self.window.pre_present_notify();
        buffer.present_with_damage(&rects)?;
        self.last_damage = current;
        self.full_frames = next_full_frames(size_changed, self.full_frames);
        Ok(())
    }

    /// Store text on the Wayland clipboard or primary selection.
    pub fn copy(&self, text: String, primary: bool) {
        if primary {
            self.clipboard.store_primary(text);
        } else {
            self.clipboard.store(text);
        }
    }

    /// Load text from the Wayland clipboard or primary selection.
    pub fn paste(&self, primary: bool) -> io::Result<String> {
        if primary {
            self.clipboard.load_primary()
        } else {
            self.clipboard.load()
        }
    }

    fn reset_presentation(&mut self) {
        self.last_damage.clear();
        self.full_frames = 2;
        self.ime_area = None;
    }

    fn update_ime_area(&mut self, term: &Terminal, focused: bool) {
        if self.last_focused != Some(focused) {
            // Re-send the cursor rectangle when focus returns; winit/IME may
            // have discarded its position while unfocused.
            self.ime_area = None;
            self.last_focused = Some(focused);
        }
        if !focused {
            return;
        }
        let Some((col, row)) = term.cursor() else {
            return;
        };
        let position = ime_cursor_position(col, row, self.size, self.origin);
        let area = (
            position,
            (
                u32::from(self.size.cell_width),
                u32::from(self.size.cell_height),
            ),
        );
        if self.ime_area == Some(area) {
            return;
        }
        self.window.set_ime_cursor_area(
            PhysicalPosition::new(position.0, position.1),
            PhysicalSize::new(area.1.0, area.1.1),
        );
        self.ime_area = Some(area);
    }

    fn resize_surface(&mut self, width: u32, height: u32) -> Result<(), Error> {
        let width = width.max(1);
        let height = height.max(1);
        if self.surface_size == (width, height) {
            return Ok(());
        }
        let width = NonZeroU32::new(width).expect("clamped width is nonzero");
        let height = NonZeroU32::new(height).expect("clamped height is nonzero");
        self.surface.resize(width, height)?;
        self.surface_size = (width.get(), height.get());
        Ok(())
    }
}

fn build_renderer(
    font: &FontDescription,
    font_size: i32,
    scale: f64,
    cursor: CursorConfig,
) -> Result<Renderer, Error> {
    let mut renderer = Renderer::new(&font_description(font, font_size), scale)?;
    renderer.configure(cursor);
    Ok(renderer)
}

fn parse_font(font: &str) -> (FontDescription, i32) {
    let mut desc = FontDescription::from_string(font);
    let size = if desc.size() <= 0 {
        DEFAULT_FONT_SIZE * pango::SCALE
    } else {
        desc.size()
    };
    let size = size.clamp(MIN_FONT_SIZE * pango::SCALE, MAX_FONT_SIZE * pango::SCALE);
    desc.set_size(size);
    (desc, size)
}

fn font_description(font: &FontDescription, size: i32) -> String {
    let mut desc = font.clone();
    desc.set_size(size);
    desc.to_string()
}

fn zoomed_font_size(base: i32, current: i32, delta: i32) -> i32 {
    let next = if delta == 0 {
        base
    } else {
        current.saturating_add(delta.saturating_mul(pango::SCALE))
    };
    next.clamp(MIN_FONT_SIZE * pango::SCALE, MAX_FONT_SIZE * pango::SCALE)
}

fn margin_px(scale: f64) -> u32 {
    (MARGIN_LOGICAL * scale)
        .round()
        .clamp(0.0, f64::from(u32::MAX)) as u32
}

/// Fit whole cells into `pixels` with balanced margins, clamped to the
/// supported grid range.
fn fit(pixels: PhysicalSize<u32>, cell: (u16, u16), scale: f64) -> (WindowSize, (u32, u32)) {
    let cell_width = cell.0.max(1);
    let cell_height = cell.1.max(1);
    let cell_w = u32::from(cell_width);
    let cell_h = u32::from(cell_height);
    let margin = margin_px(scale);

    let available_width = pixels.width.saturating_sub(margin.saturating_mul(2));
    let available_height = pixels.height.saturating_sub(margin.saturating_mul(2));
    let cols = (available_width / cell_w).min(u32::from(MAX_COLS));
    let rows = (available_height / cell_h).min(u32::from(MAX_ROWS));
    let num_cols = u16::try_from(cols).unwrap_or(MAX_COLS).max(MIN_COLS);
    let num_lines = u16::try_from(rows).unwrap_or(MAX_ROWS).max(MIN_ROWS);

    let grid_width = u32::from(num_cols) * cell_w;
    let grid_height = u32::from(num_lines) * cell_h;
    let origin = (
        pixels.width.saturating_sub(grid_width) / 2,
        pixels.height.saturating_sub(grid_height) / 2,
    );
    (
        WindowSize {
            num_cols,
            num_lines,
            cell_width,
            cell_height,
        },
        origin,
    )
}

fn desired_physical_size(cols: u16, rows: u16, cell: (u16, u16), scale: f64) -> PhysicalSize<u32> {
    let margin = margin_px(scale);
    let width = u32::from(cols)
        .saturating_mul(u32::from(cell.0.max(1)))
        .saturating_add(margin.saturating_mul(2));
    let height = u32::from(rows)
        .saturating_mul(u32::from(cell.1.max(1)))
        .saturating_add(margin.saturating_mul(2));
    PhysicalSize::new(width, height)
}

fn logical_size_covering(pixels: PhysicalSize<u32>, scale: f64) -> LogicalSize<u32> {
    let width = (f64::from(pixels.width) / scale)
        .ceil()
        .clamp(0.0, f64::from(u32::MAX));
    let height = (f64::from(pixels.height) / scale)
        .ceil()
        .clamp(0.0, f64::from(u32::MAX));
    LogicalSize::new(width as u32, height as u32)
}

fn request_grid_size(window: &Window, cols: u16, rows: u16, cell: (u16, u16), scale: f64) {
    if window.is_maximized() || window.fullscreen().is_some() {
        return;
    }
    let target = desired_physical_size(cols, rows, cell, scale);
    let current = window.inner_size();
    if current.width == target.width && current.height == target.height {
        return;
    }
    let logical = logical_size_covering(target, scale);
    let _ = window.request_inner_size(logical);
}

fn ime_cursor_position(col: usize, row: usize, size: WindowSize, origin: (u32, u32)) -> (i32, i32) {
    let x = origin.0.saturating_add(
        u32::try_from(col)
            .unwrap_or(u32::MAX)
            .saturating_mul(u32::from(size.cell_width)),
    );
    let y = origin.1.saturating_add(
        u32::try_from(row)
            .unwrap_or(u32::MAX)
            .saturating_mul(u32::from(size.cell_height)),
    );
    (
        i32::try_from(x).unwrap_or(i32::MAX),
        i32::try_from(y).unwrap_or(i32::MAX),
    )
}

fn full_required(size_changed: bool, pending_full: u8) -> bool {
    size_changed || pending_full > 0
}

fn next_full_frames(size_changed: bool, pending_full: u8) -> u8 {
    if size_changed {
        1
    } else {
        pending_full.saturating_sub(1)
    }
}

fn normalize_damage(ranges: &[Range<u32>], height: u32) -> Vec<Range<u32>> {
    let mut rows: Vec<Range<u32>> = ranges
        .iter()
        .filter_map(|range| {
            let start = range.start.min(height);
            let end = range.end.min(height);
            (start < end).then_some(start..end)
        })
        .collect();
    rows.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<u32>> = Vec::with_capacity(rows.len());
    for range in rows {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

fn full_damage(height: u32) -> Vec<Range<u32>> {
    if height == 0 {
        Vec::new()
    } else {
        std::iter::once(0..height).collect()
    }
}

/// Merge two sorted, disjoint, already clamped damage lists in linear time.
fn merge_normalized(first: &[Range<u32>], second: &[Range<u32>]) -> Vec<Range<u32>> {
    let mut merged: Vec<Range<u32>> = Vec::with_capacity(first.len() + second.len());
    let mut i = 0;
    let mut j = 0;
    while i < first.len() || j < second.len() {
        let range = if j >= second.len() || (i < first.len() && first[i].start <= second[j].start) {
            let range = &first[i];
            i += 1;
            range
        } else {
            let range = &second[j];
            j += 1;
            range
        };
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range.clone());
        }
    }
    merged
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DamagePlan {
    rows: Vec<Range<u32>>,
    full: bool,
}

/// Choose rows to copy for a frame. `last` and `current` must already be
/// normalized for `height`, so age-1 clones `current` and age-2 merges them
/// without running normalization again.
fn plan_damage(
    age: u8,
    force_full: bool,
    last: &[Range<u32>],
    current: &[Range<u32>],
    height: u32,
) -> DamagePlan {
    if force_full || !matches!(age, 1 | 2) {
        return DamagePlan {
            rows: full_damage(height),
            full: true,
        };
    }
    let rows = match age {
        1 => current.to_vec(),
        _ => merge_normalized(last, current),
    };
    DamagePlan { rows, full: false }
}

fn damage_rects(rows: &[Range<u32>], width: u32, height: u32) -> Vec<Rect> {
    let width = NonZeroU32::new(width.max(1)).expect("clamped width is nonzero");
    rows.iter()
        .filter_map(|range| {
            let start = range.start.min(height);
            let end = range.end.min(height);
            if start >= end {
                return None;
            }
            Some(Rect {
                x: 0,
                y: start,
                width,
                height: NonZeroU32::new(end - start)?,
            })
        })
        .collect()
}

/// Copy Cairo's native-endian RGB24 pixels into softbuffer's xRGB8888 words.
pub(crate) fn copy_xrgb8888(
    image: &ImageSurface,
    buffer: &mut [u32],
    width: u32,
    height: u32,
) -> Result<(), Error> {
    copy_xrgb8888_rows(
        image,
        buffer,
        width,
        height,
        std::slice::from_ref(&(0..height)),
    )
}

/// Copy only the requested full-width physical row ranges.
pub(crate) fn copy_xrgb8888_rows(
    image: &ImageSurface,
    buffer: &mut [u32],
    width: u32,
    height: u32,
    rows: &[Range<u32>],
) -> Result<(), Error> {
    let width = usize::try_from(width)?;
    let height = usize::try_from(height)?;
    let image_width = usize::try_from(image.width())?;
    let image_height = usize::try_from(image.height())?;
    let stride = usize::try_from(image.stride())?;
    let row_bytes = width
        .checked_mul(4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "row is too large"))?;
    let total = width
        .checked_mul(height)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "image is too large"))?;
    if image_width < width || image_height < height || stride < row_bytes || buffer.len() < total {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "surface and buffer dimensions differ",
        )
        .into());
    }

    image.with_data(|data| {
        for range in rows {
            let start = usize::try_from(range.start)
                .unwrap_or(usize::MAX)
                .min(height);
            let end = usize::try_from(range.end).unwrap_or(usize::MAX).min(height);
            for y in start..end {
                let row_start = y * stride;
                let row = &data[row_start..row_start + row_bytes];
                let out = &mut buffer[y * width..(y + 1) * width];
                for (pixel, bytes) in out.iter_mut().zip(row.as_chunks::<4>().0) {
                    *pixel = u32::from_ne_bytes(*bytes) & 0x00ff_ffff;
                }
            }
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pangocairo::cairo::Format;

    fn rows(pairs: &[(u32, u32)]) -> Vec<Range<u32>> {
        pairs.iter().map(|&(start, end)| start..end).collect()
    }

    #[test]
    fn fit_centers_grid_with_balanced_margins() {
        let (size, origin) = fit(PhysicalSize::new(805, 603), (8, 22), 1.0);
        assert_eq!(size.num_cols, 98);
        assert_eq!(size.num_lines, 26);
        assert_eq!((size.cell_width, size.cell_height), (8, 22));
        assert_eq!(origin, (10, 15));

        let right = 805 - origin.0 - u32::from(size.num_cols) * 8;
        let bottom = 603 - origin.1 - u32::from(size.num_lines) * 22;
        assert_eq!(right, 11);
        assert_eq!(bottom, 16);
        assert!(origin.0 >= 8 && right >= 8);
        assert!(origin.1 >= 8 && bottom >= 8);
        assert!(right - origin.0 <= 1);
        assert!(bottom - origin.1 <= 1);
    }

    #[test]
    fn fit_handles_tiny_windows_and_clamps_large_grids() {
        let cell = (8, 22);
        let tiny = fit(PhysicalSize::new(1, 1), cell, 1.0);
        assert_eq!(
            tiny.0,
            WindowSize {
                num_cols: 1,
                num_lines: 1,
                cell_width: 8,
                cell_height: 22,
            }
        );
        assert_eq!(tiny.1, (0, 0));

        let zero = fit(PhysicalSize::new(0, 0), cell, 1.25);
        assert_eq!((zero.0.num_cols, zero.0.num_lines), (1, 1));
        assert_eq!(zero.1, (0, 0));

        let wide = fit(PhysicalSize::new(100_000, 100_000), (1, 1), 1.0);
        assert_eq!(wide.0.num_cols, MAX_COLS);
        assert_eq!(wide.0.num_lines, MAX_ROWS);
        assert_eq!(wide.1, (48_976, 49_488));
    }

    #[test]
    fn fit_fractional_scale_uses_logical_margins() {
        assert_eq!(margin_px(1.0), 8);
        assert_eq!(margin_px(1.25), 10);
        assert_eq!(margin_px(1.5), 12);
        assert_eq!(margin_px(1.75), 14);
        assert_eq!(margin_px(2.0), 16);

        let (size, origin) = fit(PhysicalSize::new(920, 804), (10, 28), 1.25);
        assert_eq!(
            size,
            WindowSize {
                num_cols: 90,
                num_lines: 28,
                cell_width: 10,
                cell_height: 28,
            }
        );
        assert_eq!(origin, (10, 10));

        let (size, origin) = fit(PhysicalSize::new(1104, 948), (12, 33), 1.5);
        assert_eq!((size.num_cols, size.num_lines), (90, 28));
        assert_eq!(origin, (12, 12));
    }

    #[test]
    fn desired_size_and_logical_cover_keep_grid_at_fractional_scale() {
        let cell = (10, 28);
        let target = desired_physical_size(90, 28, cell, 1.25);
        assert_eq!(target, PhysicalSize::new(920, 804));

        let logical = logical_size_covering(target, 1.25);
        assert_eq!(logical.width, 736);
        assert_eq!(logical.height, 644);
        let width = (f64::from(logical.width) * 1.25).round() as u32;
        let height = (f64::from(logical.height) * 1.25).round() as u32;
        assert!(width >= target.width);
        assert!(height >= target.height);

        let (size, origin) = fit(PhysicalSize::new(width, height), cell, 1.25);
        assert_eq!((size.num_cols, size.num_lines), (90, 28));
        assert_eq!(origin, (10, 10));

        let tiny_target = desired_physical_size(1, 1, cell, 1.25);
        assert_eq!(tiny_target, PhysicalSize::new(30, 48));
        let tiny_logical = logical_size_covering(tiny_target, 1.25);
        assert_eq!((tiny_logical.width, tiny_logical.height), (24, 39));
        let tiny_width = (f64::from(tiny_logical.width) * 1.25).round() as u32;
        let tiny_height = (f64::from(tiny_logical.height) * 1.25).round() as u32;
        let (tiny, _) = fit(PhysicalSize::new(tiny_width, tiny_height), cell, 1.25);
        assert_eq!((tiny.num_cols, tiny.num_lines), (1, 1));
    }

    #[test]
    fn parse_font_and_zoom_clamp_sizes() {
        let (_, size) = parse_font("Monospace");
        assert_eq!(size, DEFAULT_FONT_SIZE * pango::SCALE);
        let (_, size) = parse_font("Monospace 12");
        assert_eq!(size, 12 * pango::SCALE);
        let (_, size) = parse_font("Monospace 2");
        assert_eq!(size, MIN_FONT_SIZE * pango::SCALE);
        let (_, size) = parse_font("Monospace 100");
        assert_eq!(size, MAX_FONT_SIZE * pango::SCALE);

        let base = 12 * pango::SCALE;
        assert_eq!(zoomed_font_size(base, base, 0), base);
        assert_eq!(zoomed_font_size(base, base + 2 * pango::SCALE, 0), base);
        assert_eq!(zoomed_font_size(base, base, 1), base + pango::SCALE);
        assert_eq!(zoomed_font_size(base, base, -1), base - pango::SCALE);
        assert_eq!(
            zoomed_font_size(base, 5 * pango::SCALE, -1),
            5 * pango::SCALE
        );
        assert_eq!(
            zoomed_font_size(base, 72 * pango::SCALE, 1),
            72 * pango::SCALE
        );
        assert_eq!(
            zoomed_font_size(base, base, i32::MAX),
            MAX_FONT_SIZE * pango::SCALE
        );
        assert_eq!(
            zoomed_font_size(base, base, i32::MIN),
            MIN_FONT_SIZE * pango::SCALE
        );
    }

    #[test]
    fn ime_cursor_position_uses_origin_and_cell_size() {
        let size = WindowSize {
            num_cols: 80,
            num_lines: 24,
            cell_width: 9,
            cell_height: 21,
        };
        assert_eq!(ime_cursor_position(0, 0, size, (8, 8)), (8, 8));
        assert_eq!(ime_cursor_position(2, 3, size, (10, 12)), (28, 75));
        assert_eq!(
            ime_cursor_position(usize::MAX, usize::MAX, size, (0, 0)),
            (i32::MAX, i32::MAX)
        );
    }

    #[test]
    fn copy_xrgb8888_masks_high_byte_and_keeps_native_endian() {
        let width = 2usize;
        let height = 2usize;
        let stride = width * 4;
        let values = [0xff11_2233u32, 0x8044_5566, 0x0077_8899, 0xffaa_bbcc];
        let mut data = vec![0u8; stride * height];
        for (index, value) in values.iter().enumerate() {
            let offset = index * 4;
            data[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
        }
        let surface = ImageSurface::create_for_data(
            data,
            Format::Rgb24,
            width as i32,
            height as i32,
            stride as i32,
        )
        .unwrap();

        let mut buffer = vec![0u32; width * height];
        copy_xrgb8888(&surface, &mut buffer, width as u32, height as u32).unwrap();
        assert_eq!(
            buffer,
            vec![0x0011_2233, 0x0044_5566, 0x0077_8899, 0x00aa_bbcc]
        );

        let mut small = vec![0u32; width * height - 1];
        assert!(copy_xrgb8888(&surface, &mut small, width as u32, height as u32).is_err());
    }

    #[test]
    fn normalize_damage_sorts_merges_and_clips() {
        assert_eq!(normalize_damage(&[], 10), Vec::<Range<u32>>::new());
        assert_eq!(
            normalize_damage(&rows(&[(0, 5)]), 0),
            Vec::<Range<u32>>::new()
        );
        assert_eq!(
            normalize_damage(&[5..6, 1..3, 3..4, 5..7, 9..9, 8..20, 20..25], 10),
            rows(&[(1, 4), (5, 7), (8, 10)])
        );
    }

    #[test]
    fn damage_plan_handles_age_zero_one_two_three_and_force_full() {
        let last = rows(&[(1, 3), (5, 6)]);
        let current = normalize_damage(&[5..7, 9..12], 10);
        let full = DamagePlan {
            rows: full_damage(10),
            full: true,
        };

        assert_eq!(plan_damage(0, false, &last, &current, 10), full);
        assert_eq!(plan_damage(3, false, &last, &current, 10), full);
        assert_eq!(plan_damage(4, false, &last, &current, 10), full);
        assert_eq!(plan_damage(255, false, &last, &current, 10), full);
        assert_eq!(plan_damage(1, true, &last, &current, 10), full);
        assert_eq!(plan_damage(2, true, &last, &current, 10), full);

        let one = plan_damage(1, false, &last, &current, 10);
        assert!(!one.full);
        assert_eq!(one.rows, rows(&[(5, 7), (9, 10)]));

        let two = plan_damage(2, false, &last, &current, 10);
        assert!(!two.full);
        assert_eq!(two.rows, rows(&[(1, 3), (5, 7), (9, 10)]));

        assert_eq!(
            plan_damage(1, false, &last, &[], 10),
            DamagePlan {
                rows: Vec::new(),
                full: false,
            }
        );
    }

    #[test]
    fn resize_prewarms_both_softbuffer_targets() {
        // The frame after a size change is full even if its buffer reports a
        // usable age, because the old contents have the wrong dimensions.
        let first = plan_damage(
            2,
            full_required(true, 0),
            &rows(&[(1, 2)]),
            &rows(&[(4, 5)]),
            8,
        );
        assert_eq!(
            first,
            DamagePlan {
                rows: full_damage(8),
                full: true,
            }
        );
        let pending = next_full_frames(true, 0);
        assert_eq!(pending, 1);

        // The other softbuffer still holds pre-resize content, so the next
        // presented frame must fill it in full as well.
        let second = plan_damage(
            2,
            full_required(false, pending),
            &rows(&[(4, 5)]),
            &rows(&[(6, 7)]),
            8,
        );
        assert_eq!(
            second,
            DamagePlan {
                rows: full_damage(8),
                full: true,
            }
        );
        let pending = next_full_frames(false, pending);
        assert_eq!(pending, 0);

        // Both buffers are valid again: incremental age-2 updates resume.
        let third = plan_damage(
            2,
            full_required(false, pending),
            &rows(&[(6, 7)]),
            &rows(&[(7, 8)]),
            8,
        );
        assert_eq!(
            third,
            DamagePlan {
                rows: rows(&[(6, 8)]),
                full: false,
            }
        );
        assert!(!full_required(false, 0));
        assert!(full_required(false, 1));
    }

    #[test]
    fn renderer_rebuild_prewarms_two_full_frames() {
        let pending = 2;
        let first = plan_damage(
            2,
            full_required(false, pending),
            &rows(&[(1, 2)]),
            &rows(&[(2, 3)]),
            8,
        );
        assert!(first.full);
        let pending = next_full_frames(false, pending);
        assert_eq!(pending, 1);
        let second = plan_damage(
            2,
            full_required(false, pending),
            &rows(&[(2, 3)]),
            &rows(&[(3, 4)]),
            8,
        );
        assert!(second.full);
        assert_eq!(next_full_frames(false, pending), 0);
    }

    #[test]
    fn static_frames_keep_last_damage_for_age_two() {
        // Skipped static frames leave last_damage untouched; the next age-2
        // frame merges it with the current damage instead of losing history.
        let last = rows(&[(0, 2), (4, 5)]);
        let plan = plan_damage(2, false, &last, &rows(&[(4, 7)]), 10);
        assert_eq!(
            plan,
            DamagePlan {
                rows: rows(&[(0, 2), (4, 7)]),
                full: false,
            }
        );
    }

    #[test]
    fn damage_rects_clip_and_skip_empty() {
        let rects = damage_rects(&[1..3, 3..12, 20..25, 4..4], 40, 10);
        assert_eq!(rects.len(), 2);
        assert_eq!((rects[0].x, rects[0].y), (0, 1));
        assert_eq!((rects[0].width.get(), rects[0].height.get()), (40, 2));
        assert_eq!((rects[1].x, rects[1].y), (0, 3));
        assert_eq!((rects[1].width.get(), rects[1].height.get()), (40, 7));
    }

    #[test]
    fn copy_xrgb8888_rows_only_touches_selected_rows() {
        let width = 3usize;
        let height = 4usize;
        let stride = width * 4;
        let mut data = vec![0u8; stride * height];
        for y in 0..height {
            for x in 0..width {
                let value = 0xff00_0000 | ((y * width + x) as u32 + 1);
                let offset = y * stride + x * 4;
                data[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
            }
        }
        let surface = ImageSurface::create_for_data(
            data,
            Format::Rgb24,
            width as i32,
            height as i32,
            stride as i32,
        )
        .unwrap();
        let expected_row =
            |y: usize| -> Vec<u32> { (0..width).map(|x| (y * width + x) as u32 + 1).collect() };
        let sentinel = 0xdead_beef;
        let mut buffer = vec![sentinel; width * height];
        copy_xrgb8888_rows(
            &surface,
            &mut buffer,
            width as u32,
            height as u32,
            &[1..2, 3..99],
        )
        .unwrap();
        assert!(buffer[..3].iter().all(|&pixel| pixel == sentinel));
        assert_eq!(&buffer[3..6], expected_row(1).as_slice());
        assert!(buffer[6..9].iter().all(|&pixel| pixel == sentinel));
        assert_eq!(&buffer[9..12], expected_row(3).as_slice());

        let mut untouched = vec![sentinel; width * height];
        copy_xrgb8888_rows(&surface, &mut untouched, width as u32, height as u32, &[]).unwrap();
        assert!(untouched.iter().all(|&pixel| pixel == sentinel));
    }
}
