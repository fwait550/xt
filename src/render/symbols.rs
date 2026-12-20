//! Built-in terminal symbol geometry for box drawing, block elements, and
//! Powerline separators.

use std::f64::consts::FRAC_PI_2;

use pangocairo::cairo::{Antialias, Context, Error, FillRule, Format, ImageSurface, Operator};

mod blocks;
mod lines;

const MAX_TILE_SIDE: u32 = 512;
const MAX_TILE_PIXELS: u64 = 4096;
const MAX_TILES_PER_SHAPE: usize = 8;

struct PowerlineTile {
    width: u32,
    height: u32,
    fg: u32,
    bg: u32,
    surface: ImageSurface,
}

/// Per-renderer bounded cache of precomposited RGB24 Powerline cap tiles.
/// Slots are indexed by shape and keyed by physical size and final colors.
#[derive(Default)]
pub(super) struct PowerlineTiles {
    slots: [Vec<PowerlineTile>; 2],
}

impl PowerlineTiles {
    fn get_or_build(
        &mut self,
        slot: usize,
        ch: char,
        width: u32,
        height: u32,
        fg: u32,
        bg: u32,
    ) -> Result<&ImageSurface, Error> {
        let tiles = &mut self.slots[slot];
        if let Some(index) = tiles.iter().position(|tile| {
            tile.width == width && tile.height == height && tile.fg == fg && tile.bg == bg
        }) {
            return Ok(&tiles[index].surface);
        }
        let surface = build_powerline_tile(ch, width, height, fg, bg)?;
        if tiles.len() >= MAX_TILES_PER_SHAPE {
            tiles.remove(0);
        }
        tiles.push(PowerlineTile {
            width,
            height,
            fg,
            bg,
            surface,
        });
        Ok(&tiles
            .last()
            .expect("powerline tile was just inserted")
            .surface)
    }
}

pub(super) fn is_symbol(ch: char) -> bool {
    let cp = ch as u32;
    (0x2500..=0x259F).contains(&cp) || matches!(cp, 0xE0B0 | 0xE0B2 | 0xE0B4 | 0xE0B6)
}

pub(super) fn is_half_circle(ch: char) -> bool {
    matches!(ch, '\u{e0b4}' | '\u{e0b6}')
}

pub(super) fn draw(
    cr: &Context,
    tiles: &mut PowerlineTiles,
    ch: char,
    rect: (f64, f64, f64, f64),
    colors: Option<(u32, u32)>,
) -> Result<bool, Error> {
    if !is_symbol(ch) {
        return Ok(false);
    }
    let (x, y, w, h) = rect;
    let cp = ch as u32;
    if let Some(slot) = powerline_slot(cp)
        && let Some((fg, bg)) = colors
        && cr.operator() == Operator::Over
        && integer_translation(cr)
        && let Some((width, height)) = tile_dimensions(x, y, w, h)
    {
        let tile = tiles.get_or_build(slot, ch, width, height, fg, bg)?;
        draw_tile(cr, tile, x, y, w, h)?;
        return Ok(true);
    }
    draw_uncached(cr, ch, x, y, w, h)?;
    Ok(true)
}

#[cfg(test)]
fn draw_vector(cr: &Context, ch: char, x: f64, y: f64, w: f64, h: f64) -> Result<bool, Error> {
    if !is_symbol(ch) {
        return Ok(false);
    }
    draw_uncached(cr, ch, x, y, w, h)?;
    Ok(true)
}

fn draw_uncached(cr: &Context, ch: char, x: f64, y: f64, w: f64, h: f64) -> Result<(), Error> {
    let path = cr
        .has_current_point()?
        .then(|| cr.copy_path())
        .transpose()?;
    cr.save()?;
    if path.is_some() {
        cr.new_path();
    }
    let result = draw_in_cell(cr, ch, x, y, w, h);
    let restored = cr.restore();
    cr.new_path();
    if let Some(path) = path {
        cr.append_path(&path);
    }
    result.and(restored)
}

fn draw_in_cell(cr: &Context, ch: char, x: f64, y: f64, w: f64, h: f64) -> Result<(), Error> {
    let cp = ch as u32;
    cr.translate(x, y);
    cr.set_antialias(Antialias::None);
    let w = w.max(0.0);
    let h = h.max(0.0);
    cr.rectangle(0.0, 0.0, w, h);
    cr.clip();
    cr.set_fill_rule(FillRule::Winding);
    if w <= 0.0 || h <= 0.0 {
        return Ok(());
    }
    if (0x2500..=0x257F).contains(&cp) {
        lines::draw(cr, ch, w, h)?;
    } else if (0x2580..=0x259F).contains(&cp) {
        blocks::draw(cr, ch, w, h)?;
    } else {
        draw_powerline(cr, cp, w, h)?;
    }
    Ok(())
}

fn powerline_slot(cp: u32) -> Option<usize> {
    match cp {
        0xE0B4 => Some(0),
        0xE0B6 => Some(1),
        _ => None,
    }
}

fn integer_translation(cr: &Context) -> bool {
    let matrix = cr.matrix();
    matrix.xx() == 1.0
        && matrix.yx() == 0.0
        && matrix.xy() == 0.0
        && matrix.yy() == 1.0
        && matrix.x0().is_finite()
        && matrix.y0().is_finite()
        && matrix.x0().fract() == 0.0
        && matrix.y0().fract() == 0.0
}

fn tile_dimensions(x: f64, y: f64, w: f64, h: f64) -> Option<(u32, u32)> {
    if !x.is_finite()
        || !y.is_finite()
        || !w.is_finite()
        || !h.is_finite()
        || x.fract() != 0.0
        || y.fract() != 0.0
        || w.fract() != 0.0
        || h.fract() != 0.0
        || w <= 0.0
        || h <= 0.0
        || w > f64::from(MAX_TILE_SIDE)
        || h > f64::from(MAX_TILE_SIDE)
    {
        return None;
    }
    let width = w as u32;
    let height = h as u32;
    if u64::from(width) * u64::from(height) > MAX_TILE_PIXELS {
        return None;
    }
    Some((width, height))
}

fn build_powerline_tile(
    ch: char,
    width: u32,
    height: u32,
    fg: u32,
    bg: u32,
) -> Result<ImageSurface, Error> {
    let surface = ImageSurface::create(Format::Rgb24, width as i32, height as i32)?;
    let cr = Context::new(&surface)?;
    cr.set_operator(Operator::Source);
    super::set_rgb(&cr, bg);
    cr.paint()?;
    cr.set_operator(Operator::Over);
    super::set_rgb(&cr, fg);
    draw_in_cell(&cr, ch, 0.0, 0.0, f64::from(width), f64::from(height))?;
    drop(cr);
    surface.flush();
    Ok(surface)
}

fn draw_tile(
    cr: &Context,
    tile: &ImageSurface,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> Result<(), Error> {
    let path = cr
        .has_current_point()?
        .then(|| cr.copy_path())
        .transpose()?;
    cr.save()?;
    let result = (|| -> Result<(), Error> {
        cr.new_path();
        cr.set_antialias(Antialias::None);
        cr.rectangle(x, y, w, h);
        cr.clip();
        cr.set_operator(Operator::Source);
        cr.set_source_surface(tile, x, y)?;
        cr.paint()?;
        Ok(())
    })();
    let restored = cr.restore();
    cr.new_path();
    if let Some(path) = path {
        cr.append_path(&path);
    }
    result.and(restored)
}

fn draw_powerline(cr: &Context, cp: u32, w: f64, h: f64) -> Result<(), Error> {
    if matches!(cp, 0xE0B2 | 0xE0B6) {
        cr.translate(w, 0.0);
        cr.scale(-1.0, 1.0);
    }
    cr.scale(w, h / 2.0);
    let edge = (1.0 / w).min(1.0);
    cr.rectangle(0.0, 0.0, edge, 2.0);
    cr.new_sub_path();
    if matches!(cp, 0xE0B0 | 0xE0B2) {
        cr.move_to(0.0, 0.0);
        cr.line_to(1.0, 1.0);
        cr.line_to(0.0, 2.0);
        cr.close_path();
    } else {
        cr.arc(0.0, 1.0, 1.0, -FRAC_PI_2, FRAC_PI_2);
    }
    cr.set_antialias(Antialias::Default);
    cr.fill()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use pangocairo::cairo::{Context, Format, ImageSurface};

    use super::*;

    fn render(calls: &[(char, f64, f64, f64, f64)], width: i32, height: i32) -> (Vec<u8>, usize) {
        let mut surface = ImageSurface::create(Format::A8, width, height).unwrap();
        surface.data().unwrap().fill(0);
        {
            let cr = Context::new(&surface).unwrap();
            cr.set_source_rgb(1.0, 1.0, 1.0);
            for &(ch, x, y, w, h) in calls {
                assert!(draw_vector(&cr, ch, x, y, w, h).unwrap());
            }
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let mut data = Vec::new();
        surface.with_data(|bytes| data = bytes.to_vec()).unwrap();
        (data, stride)
    }

    fn alpha(data: &[u8], stride: usize, x: usize, y: usize) -> u8 {
        data[y * stride + x]
    }

    fn rgb24_pixel(data: &[u8], stride: usize, x: usize, y: usize) -> u32 {
        let offset = y * stride + x * 4;
        u32::from_ne_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) & 0x00ff_ffff
    }

    fn surface_bytes(surface: &ImageSurface) -> Vec<u8> {
        surface.flush();
        let mut data = Vec::new();
        surface.with_data(|bytes| data = bytes.to_vec()).unwrap();
        data
    }

    fn set_rgb(cr: &Context, rgb: u32) {
        let channel = |shift: u32| f64::from((rgb >> shift) & 0xff) / 255.0;
        cr.set_source_rgb(channel(16), channel(8), channel(0));
    }

    fn render_rgb24(
        width: i32,
        height: i32,
        bg: u32,
        fg: u32,
        call: (char, f64, f64, f64, f64),
        tiled: bool,
        tiles: &mut PowerlineTiles,
    ) -> Vec<u8> {
        let surface = ImageSurface::create(Format::Rgb24, width, height).unwrap();
        {
            let cr = Context::new(&surface).unwrap();
            cr.set_operator(Operator::Source);
            set_rgb(&cr, bg);
            cr.paint().unwrap();
            cr.set_operator(Operator::Over);
            set_rgb(&cr, fg);
            let (ch, x, y, w, h) = call;
            let drawn = if tiled {
                draw(&cr, tiles, ch, (x, y, w, h), Some((fg, bg)))
            } else {
                draw_vector(&cr, ch, x, y, w, h)
            };
            assert!(drawn.unwrap());
        }
        surface_bytes(&surface)
    }

    fn assert_tile_matches_vector(
        width: i32,
        height: i32,
        bg: u32,
        fg: u32,
        call: (char, f64, f64, f64, f64),
        tiles: &mut PowerlineTiles,
    ) {
        let vector = render_rgb24(width, height, bg, fg, call, false, tiles);
        let tiled = render_rgb24(width, height, bg, fg, call, true, tiles);
        assert_eq!(
            tiled, vector,
            "tile differs: {call:?} fg={fg:06x} bg={bg:06x}"
        );
    }

    #[test]
    fn powerline_caps_fill_flat_edges_and_mirror() {
        let (data, stride) = render(
            &[
                ('\u{e0b6}', 0.0, 0.0, 8.0, 21.0),
                ('\u{e0b4}', 8.0, 0.0, 8.0, 21.0),
            ],
            16,
            21,
        );
        let mut smooth = false;
        for y in 0..21 {
            assert_eq!(alpha(&data, stride, 7, y), 255, "left flat edge row {y}");
            assert_eq!(alpha(&data, stride, 8, y), 255, "right flat edge row {y}");
            for x in 0..8 {
                let value = alpha(&data, stride, x, y);
                assert!(
                    value.abs_diff(alpha(&data, stride, 15 - x, y)) <= 8,
                    "mirror mismatch at ({x}, {y})"
                );
                smooth |= value > 0 && value < 255;
            }
        }
        assert!(smooth, "outer Powerline curve should be antialiased");
        assert_eq!(alpha(&data, stride, 0, 0), 0);
        assert_eq!(alpha(&data, stride, 15, 0), 0);
    }

    #[test]
    fn powerline_small_and_parity_sizes_fill_edge_and_clip() {
        for &(w, h) in &[
            (1.0, 1.0),
            (1.0, 2.0),
            (2.0, 1.0),
            (2.0, 3.0),
            (3.0, 2.0),
            (4.0, 5.0),
            (5.0, 4.0),
        ] {
            let width = w as i32 + 2;
            let height = h as i32 + 2;
            let (data, stride) = render(&[('\u{e0b4}', 1.0, 1.0, w, h)], width, height);
            assert_eq!(alpha(&data, stride, 0, 1), 0);
            assert_eq!(alpha(&data, stride, 1 + w as usize, 1), 0);
            assert_eq!(alpha(&data, stride, 1, 0), 0);
            assert_eq!(alpha(&data, stride, 1, 1 + h as usize), 0);
            for y in 0..h as usize {
                assert_eq!(
                    alpha(&data, stride, 1, 1 + y),
                    255,
                    "flat edge not full at size {w}x{h}, row {y}"
                );
            }
        }
    }

    #[test]
    fn powerline_restores_cairo_state_and_clip() {
        let mut surface = ImageSurface::create(Format::A8, 4, 4).unwrap();
        surface.data().unwrap().fill(0);
        let cr = Context::new(&surface).unwrap();
        cr.set_source_rgb(1.0, 1.0, 1.0);
        cr.set_antialias(Antialias::Gray);
        cr.set_fill_rule(FillRule::EvenOdd);
        cr.move_to(3.0, 3.0);
        cr.line_to(4.0, 4.0);
        assert!(draw_vector(&cr, '\u{e0b4}', 0.0, 0.0, 2.0, 2.0).unwrap());
        assert_eq!(cr.antialias(), Antialias::Gray);
        assert_eq!(cr.fill_rule(), FillRule::EvenOdd);
        assert_eq!(cr.current_point().unwrap(), (4.0, 4.0));
        cr.set_antialias(Antialias::None);
        cr.rectangle(3.0, 3.0, 1.0, 1.0);
        cr.fill().unwrap();
        drop(cr);
        let stride = surface.stride() as usize;
        let data = surface_bytes(&surface);
        assert_eq!(alpha(&data, stride, 3, 3), 255);
    }

    #[test]
    fn powerline_tile_restores_cairo_state_path_and_clip() {
        let surface = ImageSurface::create(Format::Rgb24, 4, 4).unwrap();
        let cr = Context::new(&surface).unwrap();
        cr.set_operator(Operator::Source);
        set_rgb(&cr, 0xff0000);
        cr.paint().unwrap();
        cr.set_operator(Operator::Over);
        set_rgb(&cr, 0xffffff);
        cr.set_antialias(Antialias::Gray);
        cr.set_fill_rule(FillRule::EvenOdd);
        cr.move_to(3.0, 3.0);
        cr.line_to(4.0, 4.0);
        let mut tiles = PowerlineTiles::default();
        assert!(
            draw(
                &cr,
                &mut tiles,
                '\u{e0b4}',
                (0.0, 0.0, 2.0, 2.0),
                Some((0xffffff, 0xff0000)),
            )
            .unwrap()
        );
        assert_eq!(cr.operator(), Operator::Over);
        assert_eq!(cr.antialias(), Antialias::Gray);
        assert_eq!(cr.fill_rule(), FillRule::EvenOdd);
        assert_eq!(cr.current_point().unwrap(), (4.0, 4.0));
        cr.set_antialias(Antialias::None);
        set_rgb(&cr, 0x00ff00);
        cr.rectangle(3.0, 3.0, 1.0, 1.0);
        cr.fill().unwrap();
        drop(cr);
        let stride = surface.stride() as usize;
        let data = surface_bytes(&surface);
        assert_eq!(rgb24_pixel(&data, stride, 3, 3), 0x00ff00);
    }

    #[test]
    fn powerline_tiles_match_vector_at_renderer_scales() {
        let colors = [
            (0x129ad4, 0x1e1e2e),
            (0x7f7f7f, 0x808080),
            (0xffffff, 0x000000),
            (0x000000, 0xffffff),
            (0x1e1e2e, 0x89b4fa),
            (0x89b4fa, 0x1e1e2e),
        ];
        let mut tiles = PowerlineTiles::default();
        for scale in [1.0, 1.1, 1.25, 1.5, 2.0] {
            let cell = crate::render::Renderer::new("Monospace 12", scale)
                .unwrap()
                .cell_size();
            let (w, h) = (i32::from(cell.0), i32::from(cell.1));
            for ch in ['\u{e0b4}', '\u{e0b6}'] {
                for &(fg, bg) in &colors {
                    let call = (ch, 0.0, 0.0, f64::from(w), f64::from(h));
                    assert_tile_matches_vector(w, h, bg, fg, call, &mut tiles);
                }
            }
        }
        assert!(
            tiles
                .slots
                .iter()
                .all(|slot| !slot.is_empty() && slot.len() <= MAX_TILES_PER_SHAPE)
        );

        let mut fractional = PowerlineTiles::default();
        assert_tile_matches_vector(
            10,
            23,
            0x202020,
            0xf0f0f0,
            ('\u{e0b4}', 0.5, 0.5, 7.5, 20.5),
            &mut fractional,
        );
        assert!(fractional.slots.iter().all(Vec::is_empty));
    }

    #[test]
    fn non_symbol_returns_false_without_drawing() {
        let mut surface = ImageSurface::create(Format::A8, 2, 2).unwrap();
        surface.data().unwrap().fill(0);
        {
            let cr = Context::new(&surface).unwrap();
            cr.set_source_rgb(1.0, 1.0, 1.0);
            assert!(!draw_vector(&cr, 'A', 0.0, 0.0, 2.0, 2.0).unwrap());
            assert!(!draw_vector(&cr, '中', 0.0, 0.0, 2.0, 2.0).unwrap());
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let mut data = Vec::new();
        surface.with_data(|bytes| data = bytes.to_vec()).unwrap();
        assert!(data.iter().take(stride * 2).all(|&value| value == 0));
    }
}
