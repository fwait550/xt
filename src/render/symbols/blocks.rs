//! Unicode block elements (U+2580..=U+259F) with pixel-snapped boundaries.

use pangocairo::cairo::{Context, Error};

/// Quadrants in reading order: upper-left, upper-right, lower-left, lower-right.
const QUADRANT_MASKS: [u8; 10] = [4, 8, 1, 13, 9, 7, 11, 2, 6, 14];

/// Draw one block element into the cell-local clip prepared by the caller.
///
/// The caller has already checked the character range and dimensions, saved,
/// cleared the path, clipped, translated to integer cell-local coordinates,
/// selected `Antialias::None`, and set the source color. The caller restores
/// Cairo state afterwards. Complementary blocks share rounded integer
/// boundaries so they never overlap or leave seams.
pub(super) fn draw(cr: &Context, ch: char, w: f64, h: f64) -> Result<(), Error> {
    let cp = ch as u32;
    match cp {
        0x2580 => fill_rect(cr, 0.0, 0.0, w, half(h)),
        0x2581..=0x2587 => {
            let y = split(h, 0x2588 - cp);
            fill_rect(cr, 0.0, y, w, h - y)
        }
        0x2588 => fill_rect(cr, 0.0, 0.0, w, h),
        0x2589..=0x258f => {
            let right = split(w, 0x2590 - cp);
            fill_rect(cr, 0.0, 0.0, right, h)
        }
        0x2590 => {
            let x = half(w);
            fill_rect(cr, x, 0.0, w - x, h)
        }
        0x2591..=0x2593 => {
            let alpha = f64::from(cp - 0x2590) / 4.0;
            cr.paint_with_alpha(alpha)
        }
        0x2594 => fill_rect(cr, 0.0, 0.0, w, split(h, 1)),
        0x2595 => {
            let x = split(w, 7);
            fill_rect(cr, x, 0.0, w - x, h)
        }
        0x2596..=0x259f => {
            let mask = QUADRANT_MASKS[(cp - 0x2596) as usize];
            let mx = half(w);
            let my = half(h);
            if mask & 1 != 0 {
                add_rect(cr, 0.0, 0.0, mx, my);
            }
            if mask & 2 != 0 {
                add_rect(cr, mx, 0.0, w - mx, my);
            }
            if mask & 4 != 0 {
                add_rect(cr, 0.0, my, mx, h - my);
            }
            if mask & 8 != 0 {
                add_rect(cr, mx, my, w - mx, h - my);
            }
            cr.fill()
        }
        _ => Ok(()),
    }
}

/// Snap halves to the same rounded boundary as the four-eighths split.
fn half(size: f64) -> f64 {
    split(size, 4)
}

/// Split `size` at `eighths`/8, clamped to an integer interior boundary.
fn split(size: f64, eighths: u32) -> f64 {
    let limit = (size - 1.0).floor().max(1.0);
    let boundary = (size * f64::from(eighths) / 8.0).round().max(1.0);
    boundary.min(limit)
}

fn add_rect(cr: &Context, x: f64, y: f64, w: f64, h: f64) {
    if w > 0.0 && h > 0.0 {
        cr.rectangle(x, y, w, h);
    }
}

fn fill_rect(cr: &Context, x: f64, y: f64, w: f64, h: f64) -> Result<(), Error> {
    add_rect(cr, x, y, w, h);
    cr.fill()
}

#[cfg(test)]
mod tests {
    use pangocairo::cairo::{Antialias, Context, Format, ImageSurface, Operator};

    use super::*;

    fn render(
        chars: &[char],
        width: u32,
        height: u32,
        alpha: f64,
        clip: Option<(f64, f64, f64, f64)>,
    ) -> (Vec<u8>, usize) {
        let mut surface = ImageSurface::create(Format::A8, width as i32, height as i32).unwrap();
        surface.data().unwrap().fill(0);
        {
            let cr = Context::new(&surface).unwrap();
            cr.set_operator(Operator::Over);
            cr.set_antialias(Antialias::None);
            cr.set_source_rgba(1.0, 1.0, 1.0, alpha);
            if let Some((x, y, w, h)) = clip {
                cr.rectangle(x, y, w, h);
                cr.clip();
            }
            for &ch in chars {
                draw(&cr, ch, f64::from(width), f64::from(height)).unwrap();
            }
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let mut data = Vec::new();
        surface.with_data(|bytes| data = bytes.to_vec()).unwrap();
        (data, stride)
    }

    #[test]
    fn translucent_complements_cover_each_pixel_once() {
        let complements: [&[char]; 5] = [
            &['▀', '▄'],
            &['▌', '▐'],
            &['▉', '▕'],
            &['▔', '▇'],
            &['▘', '▝', '▖', '▗'],
        ];
        let sizes = [
            (1u32, 1u32),
            (7, 15),
            (8, 16),
            (9, 17),
            (10, 18),
            (12, 20),
            (13, 21),
        ];
        for &(width, height) in &sizes {
            for chars in complements {
                let (data, stride) = render(chars, width, height, 0.5, None);
                for y in 0..height as usize {
                    for x in 0..width as usize {
                        assert_eq!(
                            data[y * stride + x],
                            128,
                            "chars={chars:?} size={width}x{height} pixel=({x},{y})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn shade_blocks_fill_only_the_clip_at_expected_alpha() {
        let width = 5u32;
        let height = 3u32;
        for (ch, expected) in [('░', 64u8), ('▒', 128), ('▓', 191)] {
            let (data, stride) = render(&[ch], width, height, 1.0, Some((1.0, 0.0, 3.0, 2.0)));
            for y in 0..height as usize {
                for x in 0..width as usize {
                    let value = data[y * stride + x];
                    if (1..4).contains(&x) && y < 2 {
                        assert!(
                            value.abs_diff(expected) <= 1,
                            "{ch} pixel=({x},{y}) alpha={value} expected={expected}"
                        );
                    } else {
                        assert_eq!(value, 0, "{ch} outside clip pixel=({x},{y})");
                    }
                }
            }
        }
    }

    #[test]
    fn non_block_characters_draw_nothing() {
        let (data, stride) = render(&['A', '中'], 4, 2, 1.0, None);
        assert!(data[..stride * 2].iter().all(|&value| value == 0));
    }
}
