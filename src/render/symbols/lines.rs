use pangocairo::cairo::{Antialias, Context, LineCap};

// Arms in left, right, up, down order. Dashes, arcs and diagonals use
// separate paths. A double line consists of two light rails one stroke apart.
const ARMS: [[u8; 4]; 128] = [
    *b"ll..", *b"hh..", *b"..ll", *b"..hh", // ─ ━ │ ┃
    *b"....", *b"....", *b"....", *b"....", // ┄ ┅ ┆ ┇
    *b"....", *b"....", *b"....", *b"....", // ┈ ┉ ┊ ┋
    *b".l.l", *b".h.l", *b".l.h", *b".h.h", // ┌ ┍ ┎ ┏
    *b"l..l", *b"h..l", *b"l..h", *b"h..h", // ┐ ┑ ┒ ┓
    *b".ll.", *b".hl.", *b".lh.", *b".hh.", // └ ┕ ┖ ┗
    *b"l.l.", *b"h.l.", *b"l.h.", *b"h.h.", // ┘ ┙ ┚ ┛
    *b".lll", *b".hll", *b".lhl", *b".llh", // ├ ┝ ┞ ┟
    *b".lhh", *b".hhl", *b".hlh", *b".hhh", // ┠ ┡ ┢ ┣
    *b"l.ll", *b"h.ll", *b"l.hl", *b"l.lh", // ┤ ┥ ┦ ┧
    *b"l.hh", *b"h.hl", *b"h.lh", *b"h.hh", // ┨ ┩ ┪ ┫
    *b"ll.l", *b"hl.l", *b"lh.l", *b"hh.l", // ┬ ┭ ┮ ┯
    *b"ll.h", *b"hl.h", *b"lh.h", *b"hh.h", // ┰ ┱ ┲ ┳
    *b"lll.", *b"hll.", *b"lhl.", *b"hhl.", // ┴ ┵ ┶ ┷
    *b"llh.", *b"hlh.", *b"lhh.", *b"hhh.", // ┸ ┹ ┺ ┻
    *b"llll", *b"hlll", *b"lhll", *b"hhll", // ┼ ┽ ┾ ┿
    *b"llhl", *b"lllh", *b"llhh", *b"hlhl", // ╀ ╁ ╂ ╃
    *b"lhhl", *b"hllh", *b"lhlh", *b"hhhl", // ╄ ╅ ╆ ╇
    *b"hhlh", *b"hlhh", *b"lhhh", *b"hhhh", // ╈ ╉ ╊ ╋
    *b"....", *b"....", *b"....", *b"....", // ╌ ╍ ╎ ╏
    *b"dd..", *b"..dd", *b".d.l", *b".l.d", // ═ ║ ╒ ╓
    *b".d.d", *b"d..l", *b"l..d", *b"d..d", // ╔ ╕ ╖ ╗
    *b".dl.", *b".ld.", *b".dd.", *b"d.l.", // ╘ ╙ ╚ ╛
    *b"l.d.", *b"d.d.", *b".dll", *b".ldd", // ╜ ╝ ╞ ╟
    *b".ddd", *b"d.ll", *b"l.dd", *b"d.dd", // ╠ ╡ ╢ ╣
    *b"dd.l", *b"ll.d", *b"dd.d", *b"ddl.", // ╤ ╥ ╦ ╧
    *b"lld.", *b"ddd.", *b"ddll", *b"lldd", // ╨ ╩ ╪ ╫
    *b"dddd", *b"....", *b"....", *b"....", // ╬ ╭ ╮ ╯
    *b"....", *b"....", *b"....", *b"....", // ╰ ╱ ╲ ╳
    *b"l...", *b"..l.", *b".l..", *b"...l", // ╴ ╵ ╶ ╷
    *b"h...", *b"..h.", *b".h..", *b"...h", // ╸ ╹ ╺ ╻
    *b"lh..", *b"..lh", *b"hl..", *b"..hl", // ╼ ╽ ╾ ╿
];

fn center(size: f64, thickness: f64) -> f64 {
    ((size - thickness) / 2.0).floor()
}

fn bar(cr: &Context, vertical: bool, from: f64, to: f64, offset: f64, thickness: f64) {
    if vertical {
        cr.rectangle(offset, from, thickness, to - from);
    } else {
        cr.rectangle(from, offset, to - from, thickness);
    }
}

#[derive(Clone, Copy)]
struct Axis {
    size: f64,
    ends: [u8; 2],
}

impl Axis {
    fn bars(self, cr: &Context, vertical: bool, cross: Axis, thin: f64) {
        let [first, second] = cross.ends;
        let straight = first == b'.' && second == b'.';
        let weight = if first == b'h' || second == b'h' {
            thin * 2.0
        } else {
            thin
        };
        for (side, &style) in self.ends.iter().enumerate() {
            if style == b'.' {
                continue;
            }
            let thickness = if style == b'h' { thin * 2.0 } else { thin };
            let start = center(cross.size, thickness);
            let rails = if style == b'd' { 2 } else { 1 };
            for (rail, &cross_end) in cross.ends.iter().take(rails).enumerate() {
                let mut offset = start;
                if style == b'd' {
                    offset += if rail == 0 { -thin } else { thin };
                }
                let mut join = if straight {
                    (self.size / 2.0).round()
                } else {
                    center(self.size, weight) + if side == 0 { weight } else { 0.0 }
                };
                if first == b'd' || second == b'd' {
                    // Turn each rail into its matching corner. A lone single
                    // arm meets the near rail of a through double line.
                    let near = if style == b'd' {
                        cross_end == b'd'
                    } else {
                        first == second && self.ends[1 - side] == b'.'
                    };
                    join += if near == (side == 0) { -thin } else { thin };
                }
                let (from, to) = if side == 0 {
                    (0.0, join)
                } else {
                    (join, self.size)
                };
                bar(cr, vertical, from, to, offset, thickness);
            }
        }
    }
}

fn dashes(cr: &Context, cp: u32, w: f64, h: f64, thin: f64) {
    let vertical = cp & 2 != 0;
    let length = if vertical { h } else { w };
    let thickness = if cp & 1 != 0 { thin * 2.0 } else { thin };
    let offset = center(if vertical { w } else { h }, thickness);
    let requested: usize = if cp >= 0x254c {
        2
    } else if cp >= 0x2508 {
        4
    } else {
        3
    };
    // At minimum zoom, keep at least one pixel per dash and per gap.
    let count = requested.min((((length + 1.0) / 2.0) as usize).max(1));
    let gap = (length / (3.0 * count as f64)).round().max(1.0);
    let step = (length + gap) / count as f64;
    for i in 0..count {
        let from = (step * i as f64).round();
        let to = (step * (i + 1) as f64).round() - gap;
        if to > from {
            bar(cr, vertical, from, to, offset, thickness);
        }
    }
}

fn stroke(
    cr: &Context,
    cp: u32,
    w: f64,
    h: f64,
    thin: f64,
) -> Result<(), pangocairo::cairo::Error> {
    cr.set_antialias(Antialias::Default);
    cr.set_line_width(thin);
    cr.set_line_cap(LineCap::Square);
    cr.set_dash(&[], 0.0);
    if cp >= 0x2571 {
        if cp != 0x2572 {
            cr.move_to(w, 0.0);
            cr.line_to(0.0, h);
        }
        if cp != 0x2571 {
            cr.move_to(0.0, 0.0);
            cr.line_to(w, h);
        }
    } else {
        let x = center(w, thin) + thin / 2.0;
        let y = center(h, thin) + thin / 2.0;
        let right = cp == 0x256d || cp == 0x2570;
        let down = cp == 0x256d || cp == 0x256e;
        let radius = x.min(w - x).min(y).min(h - y);
        let dx = if right { radius } else { -radius };
        let dy = if down { radius } else { -radius };
        let k = 1.0 - 0.552_284_749_8;
        cr.move_to(if right { w } else { 0.0 }, y);
        cr.line_to(x + dx, y);
        cr.curve_to(x + k * dx, y, x, y + k * dy, x, y + dy);
        cr.line_to(x, if down { h } else { 0.0 });
    }
    cr.stroke()
}

pub(super) fn draw(
    cr: &pangocairo::cairo::Context,
    ch: char,
    w: f64,
    h: f64,
) -> Result<(), pangocairo::cairo::Error> {
    let cp = ch as u32;
    if !(0x2500..=0x257f).contains(&cp) {
        return Ok(());
    }
    let thin = (w.min(h) / 10.0).round().max(1.0);
    match cp {
        0x2504..=0x250b | 0x254c..=0x254f => {
            dashes(cr, cp, w, h, thin);
            cr.fill()
        }
        0x256d..=0x2573 => stroke(cr, cp, w, h, thin),
        _ => {
            let [left, right, up, down] = ARMS[(cp - 0x2500) as usize];
            let horizontal = Axis {
                size: w,
                ends: [left, right],
            };
            let vertical = Axis {
                size: h,
                ends: [up, down],
            };
            horizontal.bars(cr, false, vertical, thin);
            vertical.bars(cr, true, horizontal, thin);
            cr.fill()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::draw;
    use pangocairo::cairo::{Antialias, Context, Format, ImageSurface};

    const W: usize = 17;
    const H: usize = 18;

    fn render(ch: char, w: usize, h: usize) -> Vec<u8> {
        let mut surface = ImageSurface::create(Format::A8, w as i32, h as i32).unwrap();
        surface.data().unwrap().fill(0);
        {
            let cr = Context::new(&surface).unwrap();
            cr.set_source_rgb(1.0, 1.0, 1.0);
            cr.set_antialias(Antialias::None);
            cr.save().unwrap();
            cr.rectangle(0.0, 0.0, w as f64, h as f64);
            cr.clip();
            draw(&cr, ch, w as f64, h as f64).unwrap();
            cr.restore().unwrap();
        }
        let stride = usize::try_from(surface.stride()).unwrap();
        let mut pixels = Vec::with_capacity(w * h);
        surface
            .with_data(|data| {
                for row in data.chunks_exact(stride).take(h) {
                    pixels.extend_from_slice(&row[..w]);
                }
            })
            .unwrap();
        pixels
    }

    fn ink(p: &[u8], w: usize, x: usize, y: usize) -> bool {
        p[y * w + x] != 0
    }

    fn row_ink(p: &[u8], w: usize, y: usize) -> usize {
        p.chunks_exact(w)
            .nth(y)
            .unwrap()
            .iter()
            .filter(|&&a| a != 0)
            .count()
    }

    fn col_ink(p: &[u8], w: usize, x: usize) -> usize {
        p.chunks_exact(w).filter(|row| row[x] != 0).count()
    }

    fn total_ink(p: &[u8]) -> usize {
        p.iter().filter(|&&a| a != 0).count()
    }

    #[test]
    fn lines_cover_light_heavy_double_and_half_arms() {
        let cases: [(char, bool, &[usize], &[usize]); 6] = [
            ('─', true, &[8, 9], &[7, 10]),
            ('━', true, &[7, 8, 9, 10], &[6, 11]),
            ('═', true, &[6, 7, 10, 11], &[8, 9]),
            ('│', false, &[7, 8], &[6, 9]),
            ('┃', false, &[6, 7, 8, 9], &[5, 10]),
            ('║', false, &[5, 6, 9, 10], &[7, 8]),
        ];
        for (ch, horizontal, filled, empty) in cases {
            let p = render(ch, W, H);
            for &i in filled {
                let n = if horizontal {
                    row_ink(&p, W, i)
                } else {
                    col_ink(&p, W, i)
                };
                assert_eq!(n, if horizontal { W } else { H }, "{ch} {i}");
            }
            for &i in empty {
                let n = if horizontal {
                    row_ink(&p, W, i)
                } else {
                    col_ink(&p, W, i)
                };
                assert_eq!(n, 0, "{ch} {i}");
            }
        }
        let half = render('╴', W, H);
        assert_eq!(row_ink(&half, W, 8), 9);
        assert!(ink(&half, W, 8, 8) && !ink(&half, W, 9, 8));
    }

    #[test]
    fn corners_and_crosses_connect_on_pixel_grid() {
        let corners: [(char, usize, usize, usize, usize); 4] = [
            ('┌', 3, 8, 4, 9),
            ('┐', 0, 4, 4, 9),
            ('└', 3, 8, 0, 5),
            ('┘', 0, 4, 0, 5),
        ];
        for (ch, hx0, hx1, vy0, vy1) in corners {
            let p = render(ch, 8, 9);
            for (y, row) in p.as_chunks::<8>().0.iter().enumerate() {
                for (x, &a) in row.iter().enumerate() {
                    let expected =
                        (y == 4 && (hx0..hx1).contains(&x)) || (x == 3 && (vy0..vy1).contains(&y));
                    assert_eq!(a != 0, expected, "{ch} ({x},{y})");
                }
            }
        }
        let cross = render('┼', 8, 9);
        assert_eq!(total_ink(&cross), 8 + 9 - 1);
        assert!((0..8).all(|x| ink(&cross, 8, x, 4)));
        assert!((0..9).all(|y| ink(&cross, 8, 3, y)));
        let mixed = render('╪', W, H);
        assert_eq!(row_ink(&mixed, W, 6), W);
        assert_eq!(col_ink(&mixed, W, 7), H);
    }

    #[test]
    fn dashes_keep_intentional_gaps() {
        let light = render('┄', W, H);
        assert!(ink(&light, W, 0, 8) && ink(&light, W, 3, 8) && !ink(&light, W, 4, 8));
        assert_eq!(row_ink(&light, W, 7), 0);
        let heavy = render('┅', W, H);
        assert!(ink(&heavy, W, 0, 7) && !ink(&heavy, W, 4, 7));
        assert_eq!(row_ink(&heavy, W, 6), 0);
        let vertical = render('┆', W, H);
        assert!(ink(&vertical, W, 7, 0) && !ink(&vertical, W, 7, 5));
        let double = render('╌', W, H);
        assert!(ink(&double, W, 0, 8) && !ink(&double, W, 7, 8) && ink(&double, W, 10, 8));
    }

    #[test]
    fn rounded_and_diagonal_strokes_stay_smooth_and_shaped() {
        let sharp = render('┌', W, H);
        let rounded = render('╭', W, H);
        assert_ne!(rounded, sharp);
        assert!(ink(&sharp, W, 8, 9) && !ink(&rounded, W, 8, 9));
        assert!(rounded.iter().any(|&a| a > 0 && a < 255));
        let slash = render('╱', W, H);
        let backslash = render('╲', W, H);
        let cross = render('╳', W, H);
        assert!(ink(&slash, W, 11, 5) && ink(&slash, W, 3, 14) && !ink(&slash, W, 2, 2));
        assert_ne!(slash, backslash);
        assert!(total_ink(&cross) > total_ink(&slash));
        assert!(slash.iter().any(|&a| a > 0 && a < 255));
    }

    #[test]
    fn all_box_drawing_characters_draw_ink() {
        for cp in 0x2500..=0x257f {
            let ch = char::from_u32(cp).unwrap();
            let p = render(ch, W, H);
            assert!(total_ink(&p) > 0, "U+{cp:04X}");
        }
    }
}
