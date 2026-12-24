//! Wayland window, softbuffer presentation, and clipboard integration.

use std::io;
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use pangocairo::cairo::ImageSurface;
use pangocairo::pango::{self, FontDescription};
use softbuffer::{Context, Rect, Surface};
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event_loop::ActiveEventLoop;
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
use winit::window::{CursorIcon, Fullscreen, Theme as WindowTheme, Window, WindowAttributes};

use crate::cli::Options;
use crate::config::{CursorConfig, Padding};
use crate::model::WindowSize;
use crate::paste::{ClipboardWorker, WorkerResult};
use crate::render::Renderer;
use crate::terminal::Terminal;

pub type Error = Box<dyn std::error::Error>;

const MIN_COLS: u16 = 1;
const MAX_COLS: u16 = 2048;
const MIN_ROWS: u16 = 1;
const MAX_ROWS: u16 = 1024;
const MIN_FONT_SIZE: i32 = 5;
const MAX_FONT_SIZE: i32 = 72;
const DEFAULT_FONT_SIZE: i32 = 12;

/// A terminal window with its renderer, softbuffer surface, and clipboard.
pub struct View {
    /// Background clipboard worker. It owns the smithay clipboard together
    /// with a persistent owned display handle, and drops the clipboard before
    /// that display handle when its thread exits.
    clipboard: ClipboardWorker,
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
    padding: Padding,
    cursor: CursorConfig,
    /// Renderer damage of the last presented frame, used to merge incremental
    /// updates when the back buffer's age is 2.
    last_damage: Vec<Range<u32>>,
    /// Reusable rows for the age-2 copy union.
    damage_scratch: Vec<Range<u32>>,
    /// Reusable rectangles passed to `present_with_damage`.
    rect_scratch: Vec<Rect>,
    /// Number of upcoming presented frames that must be copied in full while
    /// softbuffer's two buffers settle after a resize or renderer rebuild.
    full_frames: u8,
    ime_area: Option<((i32, i32), (u32, u32))>,
    last_focused: Option<bool>,
}

impl View {
    /// Create the terminal window and its rendering resources.
    pub fn new(
        event_loop: &ActiveEventLoop,
        options: &Options,
        light_theme: bool,
        wake: impl Fn() + Send + 'static,
    ) -> Result<Self, Error> {
        let (base_font, base_font_size) = parse_font(&options.font);
        let cols = options.cols.clamp(MIN_COLS, MAX_COLS);
        let rows = options.rows.clamp(MIN_ROWS, MAX_ROWS);
        let padding = options.config.padding;

        // Measure the font at scale 1 to obtain the logical cell size used for
        // the initial window dimensions: grid + configured padding on each side.
        // Keep the fully configured renderer so it can be reused when the
        // window reports scale 1.0 after creation.
        let scale_one_renderer =
            build_renderer(&base_font, base_font_size, 1.0, options.config.cursor)?;
        let logical_cell = scale_one_renderer.cell_size();
        let logical_size = LogicalSize::new(
            f64::from(cols) * f64::from(logical_cell.0) + 2.0 * f64::from(padding.x),
            f64::from(rows) * f64::from(logical_cell.1) + 2.0 * f64::from(padding.y),
        );

        let attributes = WindowAttributes::default()
            .with_title(options.title.as_str())
            .with_inner_size(logical_size)
            .with_maximized(options.maximized && !options.fullscreen)
            .with_fullscreen(options.fullscreen.then_some(Fullscreen::Borderless(None)))
            .with_cursor(CursorIcon::Text)
            .with_theme(Some(window_theme(light_theme)))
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
            request_grid_size(&window, cols, rows, cell, scale, padding);
        }
        let (size, origin) = fit(window.inner_size(), cell, scale, padding);

        let context = Context::new(window.clone())?;
        let surface = Surface::new(&context, window.clone())?;

        let display_handle = event_loop.owned_display_handle();
        let display = match display_handle.display_handle()?.as_raw() {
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
        // valid for the lifetime of the clipboard. `display_handle` is moved
        // together with `clipboard` into the clipboard worker; the worker
        // drops the clipboard before its owned display handle, so the display
        // stays alive until the clipboard thread has exited.
        let clipboard = unsafe { smithay_clipboard::Clipboard::new(display) };
        let clipboard = ClipboardWorker::spawn(clipboard, display_handle, wake).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("failed to start clipboard worker: {err}"),
            )
        })?;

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
            padding,
            cursor: options.config.cursor,
            last_damage: Vec::new(),
            damage_scratch: Vec::new(),
            rect_scratch: Vec::new(),
            full_frames: 0,
            ime_area: None,
            last_focused: None,
        })
    }

    /// Update the physical window geometry and grid dimensions.
    pub fn resize(&mut self, pixels: PhysicalSize<u32>) -> Result<(), Error> {
        let (size, origin) = fit(pixels, self.renderer.cell_size(), self.scale, self.padding);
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
        let (fitted, _) = fit(pixels, cell, scale, self.padding);
        if fitted.num_cols != cols || fitted.num_lines != rows {
            // Preserve the grid across scale changes when rounding in the
            // physical cell metrics would otherwise add or drop a row/column.
            request_grid_size(&self.window, cols, rows, cell, scale, self.padding);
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

    /// Update the window's preferred decoration theme (dark or light).
    pub fn set_theme(&self, light_theme: bool) {
        self.window.set_theme(Some(window_theme(light_theme)));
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
        // Renderer damage is already sorted, merged, and clamped to `height`.
        if self.renderer.damage().is_empty() && !size_changed {
            return Ok(());
        }

        self.resize_surface(width, height)?;
        let current = self.renderer.damage();
        let mut buffer = self.surface.buffer_mut()?;
        let plan = plan_damage(
            buffer.age(),
            full_required(size_changed, self.full_frames),
            &self.last_damage,
            current,
            &mut self.damage_scratch,
            height,
        );
        if plan.full {
            copy_xrgb8888(&image, &mut buffer, width, height)?;
        } else {
            copy_xrgb8888_rows(&image, &mut buffer, width, height, plan.copy)?;
        }
        damage_rects_into(plan.notify, width, height, &mut self.rect_scratch);
        self.window.pre_present_notify();
        buffer.present_with_damage(&self.rect_scratch)?;
        self.last_damage.clear();
        self.last_damage.extend_from_slice(current);
        self.full_frames = next_full_frames(size_changed, self.full_frames);
        Ok(())
    }

    /// Store text on the Wayland clipboard or primary selection.
    pub fn copy(&self, text: String, primary: bool) {
        if !self.clipboard.store(text, primary) {
            eprintln!("xt: clipboard copy failed: clipboard worker queue is full or stopped");
        }
    }

    pub fn request_capture(
        &self,
        id: u64,
        primary: bool,
        png_only: bool,
        deadline: Instant,
    ) -> bool {
        self.clipboard
            .request_capture(id, primary, png_only, deadline)
    }

    pub fn request_text(&self, id: u64, primary: bool, deadline: Instant) -> bool {
        self.clipboard.request_text(id, primary, deadline)
    }

    pub fn cancel_paste_worker(&self, id: u64) {
        self.clipboard.cancel(id);
    }

    pub fn poll_worker(&self) -> Option<WorkerResult> {
        self.clipboard.poll()
    }

    fn reset_presentation(&mut self) {
        self.last_damage.clear();
        self.full_frames = 2;
        self.ime_area = None;
    }

    fn update_ime_area(&mut self, term: &Terminal, focused: bool) {
        if !focused {
            self.ime_area = None;
            self.last_focused = Some(false);
            return;
        }
        if self.last_focused != Some(true) {
            // Re-send the cursor rectangle when focus returns; winit/IME may
            // have discarded its position while unfocused.
            self.ime_area = None;
            self.last_focused = Some(true);
        }
        let Some((col, row)) = term.ime_anchor() else {
            self.ime_area = None;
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

fn window_theme(light_theme: bool) -> WindowTheme {
    if light_theme {
        WindowTheme::Light
    } else {
        WindowTheme::Dark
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

fn padding_px(padding: Padding, scale: f64) -> (u32, u32) {
    let scale_axis = |logical: u16| {
        (f64::from(logical) * scale)
            .round()
            .clamp(0.0, f64::from(u32::MAX)) as u32
    };
    (scale_axis(padding.x), scale_axis(padding.y))
}

/// Fit whole cells into `pixels` with balanced margins, clamped to the
/// supported grid range.
fn fit(
    pixels: PhysicalSize<u32>,
    cell: (u16, u16),
    scale: f64,
    padding: Padding,
) -> (WindowSize, (u32, u32)) {
    let cell_width = cell.0.max(1);
    let cell_height = cell.1.max(1);
    let cell_w = u32::from(cell_width);
    let cell_h = u32::from(cell_height);
    let (pad_x, pad_y) = padding_px(padding, scale);

    let available_width = pixels.width.saturating_sub(pad_x.saturating_mul(2));
    let available_height = pixels.height.saturating_sub(pad_y.saturating_mul(2));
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

fn desired_physical_size(
    cols: u16,
    rows: u16,
    cell: (u16, u16),
    scale: f64,
    padding: Padding,
) -> PhysicalSize<u32> {
    let (pad_x, pad_y) = padding_px(padding, scale);
    let width = u32::from(cols)
        .saturating_mul(u32::from(cell.0.max(1)))
        .saturating_add(pad_x.saturating_mul(2));
    let height = u32::from(rows)
        .saturating_mul(u32::from(cell.1.max(1)))
        .saturating_add(pad_y.saturating_mul(2));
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

fn request_grid_size(
    window: &Window,
    cols: u16,
    rows: u16,
    cell: (u16, u16),
    scale: f64,
    padding: Padding,
) {
    if window.is_maximized() || window.fullscreen().is_some() {
        return;
    }
    let target = desired_physical_size(cols, rows, cell, scale, padding);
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

fn merge_normalized_into(first: &[Range<u32>], second: &[Range<u32>], out: &mut Vec<Range<u32>>) {
    out.clear();
    out.reserve(first.len() + second.len());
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
        if let Some(last) = out.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            out.push(range.clone());
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DamagePlan<'a> {
    copy: &'a [Range<u32>],
    notify: &'a [Range<u32>],
    full: bool,
}

/// Choose rows to copy and rows to report. `last` and `current` come from
/// `Renderer::damage` and are already sorted, merged, and height-clamped.
/// At age 2 the back buffer needs the union of both frames, while the
/// compositor only needs the current frame's damage over the displayed front.
fn plan_damage<'a>(
    age: u8,
    force_full: bool,
    last: &'a [Range<u32>],
    current: &'a [Range<u32>],
    scratch: &'a mut Vec<Range<u32>>,
    height: u32,
) -> DamagePlan<'a> {
    let full = force_full || !matches!(age, 1 | 2);
    let copy = if full {
        scratch.clear();
        if height > 0 {
            scratch.push(0..height);
        }
        scratch.as_slice()
    } else if age == 2 {
        merge_normalized_into(last, current, scratch);
        scratch.as_slice()
    } else {
        current
    };
    DamagePlan {
        copy,
        notify: if full { copy } else { current },
        full,
    }
}

fn damage_rects_into(rows: &[Range<u32>], width: u32, height: u32, out: &mut Vec<Rect>) {
    out.clear();
    out.reserve(rows.len());
    let width = NonZeroU32::new(width.max(1)).expect("clamped width is nonzero");
    out.extend(rows.iter().filter_map(|range| {
        let start = range.start.min(height);
        let end = range.end.min(height);
        (start < end).then(|| Rect {
            x: 0,
            y: start,
            width,
            height: NonZeroU32::new(end - start).expect("range is nonempty"),
        })
    }));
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
        let default = Padding::default();
        let (size, origin) = fit(PhysicalSize::new(805, 603), (8, 22), 1.0, default);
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

        let zero = Padding { x: 0, y: 0 };
        let (size, origin) = fit(PhysicalSize::new(800, 600), (8, 20), 1.0, zero);
        assert_eq!((size.num_cols, size.num_lines), (100, 30));
        assert_eq!(origin, (0, 0));

        let asymmetric = Padding { x: 4, y: 2 };
        let (size, origin) = fit(PhysicalSize::new(808, 604), (8, 20), 1.0, asymmetric);
        assert_eq!((size.num_cols, size.num_lines), (100, 30));
        assert_eq!(origin, (4, 2));
    }

    #[test]
    fn fit_handles_tiny_windows_and_clamps_large_grids() {
        let cell = (8, 22);
        let default = Padding::default();
        let tiny = fit(PhysicalSize::new(1, 1), cell, 1.0, default);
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

        let zero = fit(PhysicalSize::new(0, 0), cell, 1.25, default);
        assert_eq!((zero.0.num_cols, zero.0.num_lines), (1, 1));
        assert_eq!(zero.1, (0, 0));

        let wide = fit(PhysicalSize::new(100_000, 100_000), (1, 1), 1.0, default);
        assert_eq!(wide.0.num_cols, MAX_COLS);
        assert_eq!(wide.0.num_lines, MAX_ROWS);
        assert_eq!(wide.1, (48_976, 49_488));
    }

    #[test]
    fn fit_fractional_scale_uses_logical_margins() {
        let default = Padding::default();
        assert_eq!(padding_px(default, 1.0), (8, 8));
        assert_eq!(padding_px(default, 1.25), (10, 10));
        assert_eq!(padding_px(default, 1.5), (12, 12));
        assert_eq!(padding_px(default, 1.75), (14, 14));
        assert_eq!(padding_px(default, 2.0), (16, 16));
        assert_eq!(padding_px(Padding { x: 4, y: 2 }, 1.5), (6, 3));

        let (size, origin) = fit(PhysicalSize::new(920, 804), (10, 28), 1.25, default);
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

        let (size, origin) = fit(PhysicalSize::new(1104, 948), (12, 33), 1.5, default);
        assert_eq!((size.num_cols, size.num_lines), (90, 28));
        assert_eq!(origin, (12, 12));
    }

    #[test]
    fn desired_size_and_logical_cover_keep_grid_at_fractional_scale() {
        let cell = (10, 28);
        let default = Padding::default();
        let target = desired_physical_size(90, 28, cell, 1.25, default);
        assert_eq!(target, PhysicalSize::new(920, 804));

        let logical = logical_size_covering(target, 1.25);
        assert_eq!(logical.width, 736);
        assert_eq!(logical.height, 644);
        let width = (f64::from(logical.width) * 1.25).round() as u32;
        let height = (f64::from(logical.height) * 1.25).round() as u32;
        assert!(width >= target.width);
        assert!(height >= target.height);

        let (size, origin) = fit(PhysicalSize::new(width, height), cell, 1.25, default);
        assert_eq!((size.num_cols, size.num_lines), (90, 28));
        assert_eq!(origin, (10, 10));

        let tiny_target = desired_physical_size(1, 1, cell, 1.25, default);
        assert_eq!(tiny_target, PhysicalSize::new(30, 48));
        let tiny_logical = logical_size_covering(tiny_target, 1.25);
        assert_eq!((tiny_logical.width, tiny_logical.height), (24, 39));
        let tiny_width = (f64::from(tiny_logical.width) * 1.25).round() as u32;
        let tiny_height = (f64::from(tiny_logical.height) * 1.25).round() as u32;
        let (tiny, _) = fit(
            PhysicalSize::new(tiny_width, tiny_height),
            cell,
            1.25,
            default,
        );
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

    fn assert_plan(
        plan: DamagePlan<'_>,
        copy: Vec<Range<u32>>,
        notify: Vec<Range<u32>>,
        full: bool,
    ) {
        assert_eq!(plan.copy, copy.as_slice());
        assert_eq!(plan.notify, notify.as_slice());
        assert_eq!(plan.full, full);
    }

    #[test]
    fn damage_plan_handles_age_zero_one_two_three_and_force_full() {
        let last = rows(&[(1, 3), (5, 6)]);
        let current = rows(&[(5, 7), (9, 10)]);
        let full = rows(&[(0, 10)]);
        let mut scratch = Vec::new();
        for (age, force) in [
            (0, false),
            (3, false),
            (4, false),
            (255, false),
            (1, true),
            (2, true),
        ] {
            assert_plan(
                plan_damage(age, force, &last, &current, &mut scratch, 10),
                full.clone(),
                full.clone(),
                true,
            );
        }
        assert_plan(
            plan_damage(1, false, &last, &current, &mut scratch, 10),
            current.clone(),
            current.clone(),
            false,
        );
        assert_plan(
            plan_damage(2, false, &last, &current, &mut scratch, 10),
            rows(&[(1, 3), (5, 7), (9, 10)]),
            current.clone(),
            false,
        );
        assert_plan(
            plan_damage(1, false, &last, &[], &mut scratch, 10),
            Vec::new(),
            Vec::new(),
            false,
        );
    }

    #[test]
    fn age_two_merges_copy_reuses_scratch_and_notifies_current() {
        let last = rows(&[(1, 3)]);
        let current = rows(&[(2, 5)]);
        let mut scratch = Vec::with_capacity(3);
        {
            let plan = plan_damage(2, false, &last, &current, &mut scratch, 10);
            assert_eq!(plan.copy, rows(&[(1, 5)]).as_slice());
            assert_eq!(plan.notify, current.as_slice());
        }
        assert_eq!(scratch.as_slice(), rows(&[(1, 5)]).as_slice());
        let ptr = scratch.as_ptr();
        let cap = scratch.capacity();
        let multi_last = rows(&[(1, 3)]);
        let multi_current = rows(&[(2, 4), (6, 8)]);
        {
            let plan = plan_damage(2, false, &multi_last, &multi_current, &mut scratch, 10);
            assert_eq!(plan.copy, rows(&[(1, 4), (6, 8)]).as_slice());
            assert_eq!(plan.notify, multi_current.as_slice());
        }
        assert_eq!((scratch.as_ptr(), scratch.capacity()), (ptr, cap));
        let mut rects = Vec::new();
        damage_rects_into(&multi_current, 40, 10, &mut rects);
        assert_eq!(rects.len(), 2);
    }

    #[test]
    fn age_two_back_buffer_copy_and_present_damage_match_displayed_frame() {
        // The front buffer displays frame 2; the back buffer still holds frame 1.
        let frame1 = [1u8, 1, 1, 1];
        let frame2 = [2u8, 1, 1, 1];
        let frame3 = [2u8, 1, 3, 1];
        let last = rows(&[(0, 1)]);
        let current = rows(&[(2, 3)]);
        let mut scratch = Vec::new();
        let mut rects = Vec::new();
        let plan = plan_damage(2, false, &last, &current, &mut scratch, 4);
        let mut back = frame1;
        for range in plan.copy {
            for y in range.start..range.end {
                back[y as usize] = frame3[y as usize];
            }
        }
        assert_eq!(back, frame3);
        damage_rects_into(plan.notify, 1, 4, &mut rects);
        assert_eq!(rects.len(), 1);
        assert_eq!((rects[0].y, rects[0].height.get()), (2, 1));
        // The compositor updates the displayed frame 2 using only the
        // notified rows from the repaired back buffer.
        let mut displayed = frame2;
        for range in plan.notify {
            for y in range.start..range.end {
                displayed[y as usize] = back[y as usize];
            }
        }
        assert_eq!(displayed, frame3);
    }

    #[test]
    fn resize_prewarms_both_softbuffer_targets() {
        let mut scratch = Vec::new();
        // The frame after a size change is full even if its buffer reports a
        // usable age, because the old contents have the wrong dimensions.
        assert_plan(
            plan_damage(
                2,
                full_required(true, 0),
                &rows(&[(1, 2)]),
                &rows(&[(4, 5)]),
                &mut scratch,
                8,
            ),
            rows(&[(0, 8)]),
            rows(&[(0, 8)]),
            true,
        );
        let pending = next_full_frames(true, 0);
        assert_eq!(pending, 1);

        // The other softbuffer still holds pre-resize content, so the next
        // presented frame must fill it in full as well.
        assert_plan(
            plan_damage(
                2,
                full_required(false, pending),
                &rows(&[(4, 5)]),
                &rows(&[(6, 7)]),
                &mut scratch,
                8,
            ),
            rows(&[(0, 8)]),
            rows(&[(0, 8)]),
            true,
        );
        let pending = next_full_frames(false, pending);
        assert_eq!(pending, 0);

        // Both buffers are valid again: incremental age-2 updates resume.
        assert_plan(
            plan_damage(
                2,
                full_required(false, pending),
                &rows(&[(6, 7)]),
                &rows(&[(7, 8)]),
                &mut scratch,
                8,
            ),
            rows(&[(6, 8)]),
            rows(&[(7, 8)]),
            false,
        );
        assert!(!full_required(false, 0));
        assert!(full_required(false, 1));
    }

    #[test]
    fn renderer_rebuild_prewarms_two_full_frames() {
        let mut scratch = Vec::new();
        let pending = 2;
        assert_plan(
            plan_damage(
                2,
                full_required(false, pending),
                &rows(&[(1, 2)]),
                &rows(&[(2, 3)]),
                &mut scratch,
                8,
            ),
            rows(&[(0, 8)]),
            rows(&[(0, 8)]),
            true,
        );
        let pending = next_full_frames(false, pending);
        assert_eq!(pending, 1);
        assert_plan(
            plan_damage(
                2,
                full_required(false, pending),
                &rows(&[(2, 3)]),
                &rows(&[(3, 4)]),
                &mut scratch,
                8,
            ),
            rows(&[(0, 8)]),
            rows(&[(0, 8)]),
            true,
        );
        assert_eq!(next_full_frames(false, pending), 0);
    }

    #[test]
    fn static_frames_keep_last_damage_for_age_two() {
        // Skipped static frames leave last_damage untouched; the next age-2
        // frame merges it with the current damage instead of losing history.
        let last = rows(&[(0, 2), (4, 5)]);
        let mut scratch = Vec::new();
        assert_plan(
            plan_damage(2, false, &last, &rows(&[(4, 7)]), &mut scratch, 10),
            rows(&[(0, 2), (4, 7)]),
            rows(&[(4, 7)]),
            false,
        );
    }

    #[test]
    fn damage_rects_clip_and_skip_empty() {
        let mut rects = Vec::new();
        damage_rects_into(&[1..3, 3..12, 20..25, 4..4], 40, 10, &mut rects);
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
