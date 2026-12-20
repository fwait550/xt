use super::*;

const SCALES: [(f64, (u32, u32)); 5] = [
    (1.0, (1, 2)),
    (1.1, (2, 1)),
    (1.25, (1, 1)),
    (1.5, (2, 2)),
    (2.0, (3, 1)),
];

fn canvas(cell: (u16, u16), cols: u16, rows: u16, origin: (u32, u32)) -> (u32, u32) {
    (
        u32::from(cell.0) * u32::from(cols) + origin.0 * 2,
        u32::from(cell.1) * u32::from(rows) + origin.1 * 2,
    )
}

fn assert_incremental_matches_fresh(
    renderer: &mut Renderer,
    term: &Terminal,
    scale: f64,
    width: u32,
    height: u32,
    origin: (u32, u32),
) {
    let (damage, image) = draw_frame(renderer, term, width, height, origin, false, "");
    assert!(!damage.is_empty(), "modified frame should damage rows");
    assert_eq!(
        surface_bytes(&image),
        fresh_surface_bytes(scale, term, width, height, origin, false, ""),
        "incremental frame differs from fresh renderer at scale {scale}, origin {origin:?}"
    );
}

#[test]
fn box_drawing_runs_stay_connected() {
    let input = "\x1b[?12l\x1b[?25l\x1b[2J\x1b[1;2H│\x1b[2;2H│\x1b[3;2H│\x1b[5;2H────\x1b[1;1H";
    for (scale, origin) in SCALES {
        let (mut renderer, mut term, cell) = setup(6, 5, scale, input.as_bytes());
        let (width, height) = canvas(cell, 6, 5, origin);
        let (_, image) = draw_frame(&mut renderer, &term, width, height, origin, false, "");
        let fg = palette::resolve(Color::Foreground, &term.colors);
        let (cw, ch) = (usize::from(cell.0), usize::from(cell.1));
        let (ox, oy) = (origin.0 as usize, origin.1 as usize);

        for y in oy..oy + 3 * ch {
            assert!(
                (ox + cw..ox + 2 * cw).any(|x| pixel_at(&image, x, y) == fg),
                "scale {scale} origin {origin:?}: missing solid │ at pixel row {y}"
            );
        }
        assert!(
            (ox + cw..ox + 2 * cw).any(|x| (oy..oy + 3 * ch).all(|y| pixel_at(&image, x, y) == fg)),
            "scale {scale} origin {origin:?}: │ is not connected in one column"
        );
        for x in ox + cw..ox + 5 * cw {
            assert!(
                (oy + 4 * ch..oy + 5 * ch).any(|y| pixel_at(&image, x, y) == fg),
                "scale {scale} origin {origin:?}: missing solid ─ at pixel column {x}"
            );
        }
        assert!(
            (oy + 4 * ch..oy + 5 * ch)
                .any(|y| (ox + cw..ox + 5 * cw).all(|x| pixel_at(&image, x, y) == fg)),
            "scale {scale} origin {origin:?}: ─ is not connected in one row"
        );

        term.feed(b"\x1b[2;2H\x1b[31mX");
        assert_incremental_matches_fresh(&mut renderer, &term, scale, width, height, origin);
    }
}

#[test]
fn solid_backgrounds_and_full_blocks_have_no_seams() {
    let input = "\x1b[?12l\x1b[?25l\x1b[2J\x1b[48;2;17;34;51m\
        \x1b[1;1H   \x1b[2;1H   \x1b[3;1H   \
        \x1b[0m\x1b[38;2;85;170;255m\
        \x1b[1;5H███\x1b[2;5H███\x1b[3;5H███\x1b[0m";
    const BG: u32 = 0x112233;
    const BLOCK: u32 = 0x55aaff;
    for (scale, origin) in SCALES {
        let (mut renderer, mut term, cell) = setup(8, 3, scale, input.as_bytes());
        let (width, height) = canvas(cell, 8, 3, origin);
        let (_, image) = draw_frame(&mut renderer, &term, width, height, origin, false, "");
        let (cw, ch) = (usize::from(cell.0), usize::from(cell.1));
        let (ox, oy) = (origin.0 as usize, origin.1 as usize);

        for y in oy..oy + 3 * ch {
            for x in ox..ox + 3 * cw {
                assert_eq!(
                    pixel_at(&image, x, y),
                    BG,
                    "background seam at ({x}, {y}), scale {scale}, origin {origin:?}"
                );
            }
            for x in ox + 4 * cw..ox + 7 * cw {
                assert_eq!(
                    pixel_at(&image, x, y),
                    BLOCK,
                    "full-block seam at ({x}, {y}), scale {scale}, origin {origin:?}"
                );
            }
        }

        term.feed(b"\x1b[2;2H\x1b[48;2;34;51;68m \x1b[0m\x1b[2;6H\x1b[38;2;255;0;0m\xe2\x96\x88");
        assert_incremental_matches_fresh(&mut renderer, &term, scale, width, height, origin);
    }
}

#[test]
fn powerline_caps_are_flush_and_keep_outer_corners_clear() {
    let input = "\x1b[?12l\x1b[?25l\x1b[2J\x1b[0m\
        \x1b[1;1H\x1b[38;2;18;154;212m\u{e0b6}\
        \x1b[48;2;18;154;212m\x1b[39m \x1b[49m\x1b[38;2;18;154;212m\u{e0b4}\x1b[0m";
    const BAR: u32 = 0x129ad4;
    for (scale, origin) in SCALES {
        let (mut renderer, mut term, cell) = setup(3, 1, scale, input.as_bytes());
        let (width, height) = canvas(cell, 3, 1, origin);
        let (_, image) = draw_frame(&mut renderer, &term, width, height, origin, false, "");
        let bg = palette::resolve(Color::Background, &term.colors);
        let (cw, ch) = (usize::from(cell.0), usize::from(cell.1));
        let (ox, oy) = (origin.0 as usize, origin.1 as usize);

        for y in oy..oy + ch {
            assert_eq!(
                pixel_at(&image, ox + cw - 1, y),
                BAR,
                "left cap inner edge gap at row {y}, scale {scale}, origin {origin:?}"
            );
            for x in ox + cw..ox + 2 * cw {
                assert_eq!(
                    pixel_at(&image, x, y),
                    BAR,
                    "middle background seam at ({x}, {y}), scale {scale}, origin {origin:?}"
                );
            }
            assert_eq!(
                pixel_at(&image, ox + 2 * cw, y),
                BAR,
                "right cap inner edge gap at row {y}, scale {scale}, origin {origin:?}"
            );
        }
        for (x, y, corner) in [
            (ox, oy, "left top"),
            (ox, oy + ch - 1, "left bottom"),
            (ox + 3 * cw - 1, oy, "right top"),
            (ox + 3 * cw - 1, oy + ch - 1, "right bottom"),
        ] {
            assert_eq!(
                pixel_at(&image, x, y),
                bg,
                "{corner} outer corner should be background at scale {scale}, origin {origin:?}"
            );
        }

        term.feed(b"\x1b[1;2H\x1b[48;2;90;40;10m ");
        assert_incremental_matches_fresh(&mut renderer, &term, scale, width, height, origin);
    }
}
