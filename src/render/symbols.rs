//! Built-in terminal symbol geometry for box drawing, block elements, and
//! Powerline separators.

use std::f64::consts::FRAC_PI_2;

use pangocairo::cairo::{Antialias, Context, Error, FillRule};

mod blocks;
mod lines;

pub(super) fn draw(cr: &Context, ch: char, x: f64, y: f64, w: f64, h: f64) -> Result<bool, Error> {
    let cp = ch as u32;
    if !(0x2500..=0x259F).contains(&cp) && !matches!(cp, 0xE0B0 | 0xE0B2 | 0xE0B4 | 0xE0B6) {
        return Ok(false);
    }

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
    result.and(restored)?;
    Ok(true)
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
                assert!(draw(&cr, ch, x, y, w, h).unwrap());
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
        assert!(draw(&cr, '\u{e0b4}', 0.0, 0.0, 2.0, 2.0).unwrap());
        assert_eq!(cr.antialias(), Antialias::Gray);
        assert_eq!(cr.fill_rule(), FillRule::EvenOdd);
        assert_eq!(cr.current_point().unwrap(), (4.0, 4.0));
        cr.set_antialias(Antialias::None);
        cr.rectangle(3.0, 3.0, 1.0, 1.0);
        cr.fill().unwrap();
        drop(cr);
        surface.flush();
        let stride = surface.stride() as usize;
        let mut data = Vec::new();
        surface.with_data(|bytes| data = bytes.to_vec()).unwrap();
        assert_eq!(alpha(&data, stride, 3, 3), 255);
    }

    #[test]
    fn non_symbol_returns_false_without_drawing() {
        let mut surface = ImageSurface::create(Format::A8, 2, 2).unwrap();
        surface.data().unwrap().fill(0);
        {
            let cr = Context::new(&surface).unwrap();
            cr.set_source_rgb(1.0, 1.0, 1.0);
            assert!(!draw(&cr, 'A', 0.0, 0.0, 2.0, 2.0).unwrap());
            assert!(!draw(&cr, '中', 0.0, 0.0, 2.0, 2.0).unwrap());
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let mut data = Vec::new();
        surface.with_data(|bytes| data = bytes.to_vec()).unwrap();
        assert!(data.iter().take(stride * 2).all(|&value| value == 0));
    }
}
