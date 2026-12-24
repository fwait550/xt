//! Lightweight headless performance benchmark for manual release runs.
use crate::config::Config;
use crate::model::{Color, Row, StyleFlags, WindowSize};
use crate::render::Renderer;
use crate::terminal::Terminal;
use crate::window::{copy_xrgb8888, copy_xrgb8888_rows};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use pangocairo::cairo::{Format, ImageSurface};
use std::hint::black_box;
use std::ops::Range;
use std::time::Instant;
const COLS: u16 = 120;
const ROWS: u16 = 36;
const CELL: (u16, u16) = (8, 16);
const BOTTOM: usize = ROWS as usize - 1;
const BOTTOM_CURSOR: Option<(usize, usize)> = Some((0, BOTTOM));
const DEBUG: bool = cfg!(debug_assertions);
const WARMUP: usize = 2;
const ROUNDS: usize = 7;
const ASCII_LINE: &[u8] =
    b"2026-01-01T01:23:45Z INFO worker completed request /index.html in 14ms\r\n";
const ASCII_TEXT: &str = "2026-01-01T01:23:45Z INFO worker completed request /index.html in 14ms";
const ANSI_LINE: &[u8] = b"\x1b[32mINFO\x1b[0m GET \x1b[1;34m/api/test\x1b[0m 200 128 bytes\r\n";
const ANSI_TEXT: &str = "INFO GET /api/test 200 128 bytes";
const UNICODE_LINE: &str = "终端输出测试，快速滚动中英文混合日志和宽字符。\r\n";
const UNICODE_TEXT: &str = "终端输出测试，快速滚动中英文混合日志和宽字符。";
const MIXED_LINE: &str = "2026-01-01 12:00:01 INFO 中文日志 mixed 42 items\r\n";
const MIXED_TEXT: &str = "2026-01-01 12:00:01 INFO 中文日志 mixed 42 items";
const EMOJI_LINE: &str = "组合 e\u{301} a\u{308}\u{323} 表情 🙂👍🏽👩‍💻 混合\r\n";
const EMOJI_TEXT: &str = "组合 e\u{301} a\u{308}\u{323} 表情 🙂👍🏽👩‍💻 混合";
const RICH_LINE: &str =
    "\x1b[1;31m错误\x1b[0m ERROR \x1b[38;2;80;160;240mtruecolor 蓝色文本\x1b[0m ok\r\n";
const RICH_TEXT: &str = "错误 ERROR truecolor 蓝色文本 ok";
const WRAP_TEXT: &str = concat!(
    "WIDE-LINE ",
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    " 中文混合超宽行 abc def ghi 1234567890 ",
    "中文宽字符中文宽字符中文宽字符中文宽字符中文宽字符中文宽字符中文宽字符中文宽字符",
);
const CJK_LINE: &str = "终端输出测试，快速滚动中英文混合日志和宽字符。e\u{301}。";
const FIXED_LINE: &str = "xt bench row 00 0123456789 abcdefghijklmnopqrstuvwxyz";
const IMAGE_PIXEL: u32 = 0x000a_0a00;
const IMAGE_EDIT_A: &[u8] = b"\x1b7\x1b[36;120HA\x1b8";
const IMAGE_EDIT_B: &[u8] = b"\x1b7\x1b[36;120HB\x1b8";
const IMAGE_EDIT_RESTORE: &[u8] = b"\x1b7\x1b[36;120H\x1b[K\x1b8";

fn window(cols: u16, rows: u16, cell: (u16, u16)) -> WindowSize {
    WindowSize {
        num_cols: cols,
        num_lines: rows,
        cell_width: cell.0,
        cell_height: cell.1,
    }
}

fn measure(ops: usize, mut op: impl FnMut()) -> u128 {
    for _ in 0..WARMUP {
        for _ in 0..ops {
            op();
        }
    }
    let mut samples = [0u128; ROUNDS];
    for sample in &mut samples {
        let start = Instant::now();
        for _ in 0..ops {
            op();
        }
        *sample = start.elapsed().as_nanos() / ops as u128;
    }
    samples.sort_unstable();
    samples[ROUNDS / 2]
}

fn report(scene: &str, ns: u128, checksum: u64) {
    println!("{scene:<24} {ns:>12} ns/op  checksum={checksum:016x}");
}

fn mix(hash: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn row_text(row: &Row) -> String {
    let mut text = String::new();
    for cell in &row.cells {
        if cell.width == 0 {
            continue;
        }
        text.push(cell.ch);
        let extra: &str = &cell.extra;
        text.push_str(extra);
    }
    text.trim_end_matches(' ').to_owned()
}

fn terminal_checksum(term: &Terminal) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325;
    for y in 0..usize::from(term.size.num_lines) {
        mix(&mut hash, row_text(term.row(y)).as_bytes());
    }
    let (x, y) = term.cursor().unwrap_or((usize::MAX, usize::MAX));
    mix(&mut hash, &(x as u64).to_le_bytes());
    mix(&mut hash, &(y as u64).to_le_bytes());
    hash
}

fn check_history(term: &mut Terminal, expected: &str) {
    term.scroll(5000);
    assert_eq!(term.view(), 5000);
    assert_eq!(row_text(term.row(0)), expected);
    term.scroll(-5000);
    assert_eq!(term.view(), 0);
}

fn check_wrapped_log(term: &mut Terminal, expected: &str) {
    assert_eq!(row_text(term.row(BOTTOM)), "");
    let mut start = BOTTOM - 1;
    while start > 0 && term.row(start - 1).wrapped {
        start -= 1;
    }
    assert!(start < BOTTOM - 1, "expected soft wrap");
    assert!(term.row(start).wrapped);
    assert!(!term.row(BOTTOM - 1).wrapped);
    let mut text = String::new();
    for y in start..=BOTTOM - 1 {
        text.push_str(&row_text(term.row(y)));
    }
    assert_eq!(text, expected);
    term.scroll(5000);
    assert_eq!(term.view(), 5000);
    let oldest = row_text(term.row(0));
    assert!(!oldest.is_empty());
    assert!(expected.contains(&oldest));
    let mut y = 0;
    while term.row(y).wrapped {
        y += 1;
        assert!(y < usize::from(ROWS));
    }
    y += 1;
    assert!(y < usize::from(ROWS));
    let mut line = String::new();
    loop {
        let row = term.row(y);
        line.push_str(&row_text(row));
        if !row.wrapped {
            break;
        }
        y += 1;
        assert!(y < usize::from(ROWS));
    }
    assert_eq!(line, expected);
    term.scroll(-5000);
    assert_eq!(term.view(), 0);
}

fn run_log(name: &str, line: &[u8], expected: &str) {
    // Each op feeds 256 steady-state log lines after history is full.
    let mut term = Terminal::new(window(COLS, ROWS, CELL));
    term.feed(&line.repeat(5000 + usize::from(ROWS) + 64));
    let payload = line.repeat(256);
    let ns = measure(1, || term.feed(black_box(payload.as_slice())));
    assert!(term.take_replies().is_empty());
    assert_eq!(term.cursor(), BOTTOM_CURSOR);
    if name == "log_wrap_256" {
        check_wrapped_log(&mut term, expected);
    } else {
        assert_eq!(row_text(term.row(BOTTOM - 1)), expected);
        if name == "log_ansi_256" {
            assert_eq!(term.row(BOTTOM - 1).cells[0].style.fg, Color::Indexed(2));
        }
        if name == "log_rich_256" {
            let row = term.row(BOTTOM - 1);
            assert_eq!(row.cells[0].style.fg, Color::Indexed(1));
            assert!(row.cells[0].style.flags.contains(StyleFlags::BOLD));
            let blue = row
                .cells
                .iter()
                .find(|cell| cell.ch == 't')
                .expect("truecolor cell");
            assert_eq!(blue.style.fg, Color::Rgb(80, 160, 240));
        }
        check_history(&mut term, expected);
    }
    report(name, ns, terminal_checksum(&term));
}

fn run_resize() {
    // Each op switches width once across 5000 short lines in history.
    let mut term = Terminal::new(window(COLS, ROWS, CELL));
    let input: String = (0..5000 + usize::from(ROWS) - 1)
        .map(|i| format!("{i:05}\r\n"))
        .collect();
    term.feed(input.as_bytes());
    const WIDTHS: [u16; 6] = [40, 80, 200, 30, 80, 120];
    let mut index = 0usize;
    let ns = measure(WIDTHS.len() * if DEBUG { 1 } else { 4 }, || {
        let cols = WIDTHS[index % WIDTHS.len()];
        index += 1;
        term.resize(black_box(window(cols, ROWS, CELL)));
    });
    assert_eq!(term.size.num_cols, COLS);
    assert_eq!(term.cursor(), BOTTOM_CURSOR);
    assert_eq!(row_text(term.row(BOTTOM - 1)), "05034");
    check_history(&mut term, "00000");
    report("resize_5000_short", ns, terminal_checksum(&term));
}

fn render_setup_at(scale: f64) -> (Renderer, Terminal, u32, u32, (u16, u16)) {
    let mut config = Config::default();
    config.cursor.blink = false;
    config.cursor.unfocused_blink = false;
    config.cursor.trail_duration = 0;
    let mut renderer = Renderer::new(&config.font, scale).unwrap();
    let cell = renderer.cell_size();
    let mut term = Terminal::new(window(COLS, ROWS, cell));
    term.configure(&config, crate::config::ColorScheme::Dark);
    renderer.configure(config.cursor);
    let width = u32::from(cell.0) * u32::from(COLS);
    let height = u32::from(cell.1) * u32::from(ROWS);
    (renderer, term, width, height, cell)
}

fn render_setup() -> (Renderer, Terminal, u32, u32, (u16, u16)) {
    render_setup_at(1.0)
}

fn fixed_frame() -> (Renderer, Terminal, u32, u32, (u16, u16)) {
    let (renderer, mut term, width, height, cell) = render_setup();
    let mut input: String = (0..usize::from(ROWS))
        .map(|y| format!("\x1b[{};1H{FIXED_LINE}", y + 1))
        .collect();
    input.push_str("\x1b[36;1H");
    term.feed(input.as_bytes());
    assert_eq!(row_text(term.row(0)), FIXED_LINE);
    assert_eq!(term.cursor(), BOTTOM_CURSOR);
    (renderer, term, width, height, cell)
}

fn draw(renderer: &mut Renderer, term: &Terminal, width: u32, height: u32) {
    let result = renderer.draw(black_box(term), width, height, (0, 0), true, "");
    black_box(result.unwrap());
}

fn draw_frame(renderer: &mut Renderer, term: &Terminal, width: u32, height: u32) -> (u64, u32) {
    let surface = renderer
        .draw(term, width, height, (0, 0), true, "")
        .unwrap();
    let stride = surface.stride() as usize;
    let mut hash = 0xcbf2_9ce4_8422_2325;
    let mut pixel = 0u32;
    surface
        .with_data(|data| {
            mix(&mut hash, data);
            let offset = 10 * stride + 10 * 4;
            let bytes: [u8; 4] = data[offset..offset + 4].try_into().unwrap();
            pixel = u32::from_ne_bytes(bytes) & 0x00ff_ffff;
        })
        .unwrap();
    (hash, pixel)
}

fn run_render_static() {
    // Each op draws the same 120x36 frame.
    let (mut renderer, term, width, height, _) = fixed_frame();
    let ns = measure(if DEBUG { 1 } else { 16 }, || {
        draw(&mut renderer, &term, width, height);
    });
    assert!(renderer.damage().is_empty());
    let (checksum, _) = draw_frame(&mut renderer, &term, width, height);
    report("render_static_120x36", ns, checksum);
}

fn run_render_edit() {
    // Each op changes one cell on row 0 and redraws that row.
    const A: &[u8] = b"\x1b7\x1b[1;1HA\x1b8";
    const B: &[u8] = b"\x1b7\x1b[1;1HB\x1b8";
    let (mut renderer, mut term, width, height, cell) = fixed_frame();
    let mut last = b'x';
    let ns = measure(if DEBUG { 1 } else { 4 }, || {
        let (next, change) = if last == b'A' { (b'B', B) } else { (b'A', A) };
        last = next;
        term.feed(black_box(change));
        draw(&mut renderer, &term, width, height);
    });
    assert_eq!(
        renderer.damage(),
        std::slice::from_ref(&(0..u32::from(cell.1)))
    );
    assert_eq!(term.row(0).cells[0].ch, char::from(last));
    assert_eq!(&row_text(term.row(0))[1..], &FIXED_LINE[1..]);
    assert_eq!(term.cursor(), BOTTOM_CURSOR);
    let (checksum, _) = draw_frame(&mut renderer, &term, width, height);
    report("render_edit_single_cell", ns, checksum);
}

fn run_render_unicode() {
    // Each op toggles reverse to force a full redraw of the same CJK frame.
    let (mut renderer, mut term, width, height, _) = render_setup();
    let line = CJK_LINE.repeat(2);
    let mut input: String = (0..usize::from(ROWS))
        .map(|y| format!("\x1b[{};1H{}", y + 1, line))
        .collect();
    input.push_str("\x1b[1;120H");
    term.feed(input.as_bytes());
    assert_eq!(row_text(term.row(0)), line);
    assert_eq!(term.cursor(), Some((119, 0)));
    let row = term.row(0);
    assert!(row.cells.iter().any(|cell| cell.width == 2));
    let ns = measure(if DEBUG { 2 } else { 4 }, || {
        term.reverse = !term.reverse;
        draw(&mut renderer, &term, width, height);
    });
    assert!(!term.reverse);
    assert_eq!(renderer.damage(), std::slice::from_ref(&(0..height)));
    let (checksum, _) = draw_frame(&mut renderer, &term, width, height);
    report("render_unicode_repeat", ns, checksum);
}

fn image_setup() -> (Renderer, Terminal, u32, u32) {
    let (renderer, mut term, width, height, _) = render_setup();
    let rgb: Vec<u8> = (0..256u32)
        .flat_map(|y| (0..256u32).flat_map(move |x| [x as u8, y as u8, (x ^ y) as u8]))
        .collect();
    let encoded = STANDARD.encode(&rgb);
    let apc = format!("\x1b_Ga=T,f=24,s=256,v=256,i=1,C=1;{encoded}\x1b\\");
    term.feed(apc.as_bytes());
    assert!(term.take_replies().windows(2).any(|window| window == b"OK"));
    assert!(!term.graphics().is_empty() && term.cursor() == Some((0, 0)));
    (renderer, term, width, height)
}

fn run_render_image() {
    // Each op toggles reverse to force a full redraw of the same 256x256 image.
    let (mut renderer, mut term, width, height) = image_setup();
    let (baseline, _) = draw_frame(&mut renderer, &term, width, height);
    let ns = measure(if DEBUG { 2 } else { 4 }, || {
        term.reverse = !term.reverse;
        draw(&mut renderer, &term, width, height);
    });
    assert!(!term.reverse);
    assert_eq!(renderer.damage(), std::slice::from_ref(&(0..height)));
    assert!(!term.graphics().is_empty());
    let (checksum, pixel) = draw_frame(&mut renderer, &term, width, height);
    assert_eq!((pixel, checksum), (IMAGE_PIXEL, baseline));
    report("render_image_256x256", ns, checksum);
}

fn run_render_image_static() {
    // Each op requests a frame without changing the image or text.
    let (mut renderer, term, width, height) = image_setup();
    let (baseline, _) = draw_frame(&mut renderer, &term, width, height);
    let ns = measure(if DEBUG { 1 } else { 16 }, || {
        draw(&mut renderer, &term, width, height);
    });
    assert!(!term.graphics().is_empty());
    let (checksum, pixel) = draw_frame(&mut renderer, &term, width, height);
    assert_eq!((pixel, checksum), (IMAGE_PIXEL, baseline));
    report("render_image_static", ns, checksum);
}

fn run_render_image_edit() {
    // Each op alternates the last cell. Restore the blank cell after timing.
    let (mut renderer, mut term, width, height) = image_setup();
    let (baseline, _) = draw_frame(&mut renderer, &term, width, height);
    let seqs = [IMAGE_EDIT_A, IMAGE_EDIT_B];
    let mut last = 1usize;
    let ns = measure(if DEBUG { 1 } else { 4 }, || {
        last ^= 1;
        term.feed(black_box(seqs[last]));
        draw(&mut renderer, &term, width, height);
    });
    let cell = &term.row(BOTTOM).cells[COLS as usize - 1];
    assert!(cell.ch != ' ' && cell.ch == char::from(b"AB"[last]));
    assert!(!term.graphics().is_empty());
    let (edited, pixel) = draw_frame(&mut renderer, &term, width, height);
    assert_eq!(pixel, IMAGE_PIXEL);
    assert_ne!(edited, baseline);
    term.feed(IMAGE_EDIT_RESTORE);
    let (checksum, pixel) = draw_frame(&mut renderer, &term, width, height);
    assert_eq!((pixel, checksum), (IMAGE_PIXEL, baseline));
    report("render_image_edit", ns, checksum);
}

fn run_copy_case(name: &str, width: u32, height: u32, rows: Option<&[Range<u32>]>, ops: usize) {
    let pixels = width as usize * height as usize;
    let mut data = Vec::with_capacity(pixels * 4);
    for index in 0..pixels {
        data.extend_from_slice(&(0xff00_0000 | (0x010203 + index as u32)).to_ne_bytes());
    }
    let surface = ImageSurface::create_for_data(
        data,
        Format::Rgb24,
        width as i32,
        height as i32,
        (width * 4) as i32,
    )
    .unwrap();
    let sentinel = 0xdead_beef;
    let mut targets = [vec![sentinel; pixels], vec![sentinel; pixels]];
    let mut which = 0usize;
    let ns = measure(if DEBUG { 1 } else { ops }, || {
        let target: &mut [u32] = &mut targets[which];
        which ^= 1;
        match rows {
            Some(rows) => copy_xrgb8888_rows(
                black_box(&surface),
                black_box(target),
                width,
                height,
                black_box(rows),
            )
            .unwrap(),
            None => copy_xrgb8888(black_box(&surface), black_box(target), width, height).unwrap(),
        }
    });
    for y in 0..height as usize {
        let copied = rows.is_none_or(|ranges| {
            ranges
                .iter()
                .any(|range| y as u32 >= range.start && (y as u32) < range.end)
        });
        for x in 0..width as usize {
            let index = y * width as usize + x;
            let expected = if copied {
                0x010203 + index as u32
            } else {
                sentinel
            };
            assert_ne!(expected, 0, "{name}: zero pixel");
            assert_eq!(targets[0][index], expected, "{name}: target 0 at {x},{y}");
            assert_eq!(targets[1][index], expected, "{name}: target 1 at {x},{y}");
        }
    }
    let mut checksum = 0xcbf2_9ce4_8422_2325;
    for &word in &targets[0] {
        mix(&mut checksum, &word.to_ne_bytes());
    }
    assert_ne!(checksum, 0, "{name}: zero checksum");
    let copied_rows: u32 = rows.map_or(height, |r| r.iter().map(|x| x.end - x.start).sum());
    let bytes = u64::from(width) * u64::from(copied_rows) * 4;
    println!("{name:<26} {ns:>12} ns/op  bytes={bytes:>10}  checksum={checksum:016x}");
}

#[test]
#[ignore = "manual copy benchmark"]
fn benchmark_copy_xrgb8888() {
    let line = 100..123;
    let gap = [100..123, 125..148];
    run_copy_case("copy_full_1216x844", 1216, 844, None, 16);
    run_copy_case(
        "copy_rows_1line_1216x844",
        1216,
        844,
        Some(std::slice::from_ref(&line)),
        64,
    );
    run_copy_case("copy_rows_gap2_1216x844", 1216, 844, Some(&gap), 64);
    run_copy_case("copy_full_1920x1080", 1920, 1080, None, 8);
    run_copy_case("copy_full_3840x2160", 3840, 2160, None, 4);
}

#[test]
#[ignore = "manual performance benchmark"]
fn benchmark() {
    run_log("log_ascii_256", ASCII_LINE, ASCII_TEXT);
    run_log("log_ansi_256", ANSI_LINE, ANSI_TEXT);
    run_log("log_unicode_256", UNICODE_LINE.as_bytes(), UNICODE_TEXT);
    run_log("log_mixed_256", MIXED_LINE.as_bytes(), MIXED_TEXT);
    run_log("log_emoji_256", EMOJI_LINE.as_bytes(), EMOJI_TEXT);
    run_log("log_rich_256", RICH_LINE.as_bytes(), RICH_TEXT);
    let wrap_line = format!("{WRAP_TEXT}\r\n");
    run_log("log_wrap_256", wrap_line.as_bytes(), WRAP_TEXT);
    run_resize();
    run_render_static();
    run_render_edit();
    run_render_unicode();
    run_render_image();
    run_render_image_static();
    run_render_image_edit();
}

fn symbols_row(row: usize, selected: bool) -> String {
    let text = format!(" M{row:02} file_{row:02}.rs");
    if selected {
        format!(
            "\x1b[{row};41H\x1b[38;2;88;166;255m\u{e0b6}\x1b[48;2;88;166;255m\x1b[38;2;15;20;30m{text:<37}\x1b[49m\x1b[38;2;88;166;255m\u{e0b4}\x1b[0m"
        )
    } else {
        format!("\x1b[{row};41H\x1b[0m{text:<39}\x1b[0m")
    }
}

#[test]
#[ignore = "manual symbol benchmark"]
fn benchmark_symbols() {
    let mut yazi = String::from("\x1b[?12l\x1b[?25l\x1b[0m\x1b[2J");
    for row in 1..usize::from(ROWS) {
        let left = format!(" L{row:02} parent dir");
        let mid = format!(" M{row:02} file_{row:02}.rs");
        let right = format!(" R{row:02} preview line");
        yazi.push_str(&format!(
            "\x1b[{row};1H\x1b[0m{left:<39}\x1b[36m│\x1b[0m{mid:<39}\x1b[36m│\x1b[0m{right:<40}"
        ));
    }
    yazi.push_str("\x1b[36;1H\x1b[38;2;255;213;79m\u{e0b6}\x1b[48;2;255;213;79m\x1b[30m");
    yazi.push_str(&format!("{:<118}", " Yazi  normal  tabs  ~/project "));
    yazi.push_str("\x1b[49m\x1b[38;2;255;213;79m\u{e0b4}\x1b[0m");
    yazi.push_str(&symbols_row(5, true));

    let (mut renderer, mut term, width, height, cell) = render_setup_at(1.1);
    term.feed(yazi.as_bytes());
    let row_height = u32::from(cell.1);
    for row in 0..usize::from(ROWS) - 1 {
        let cells = &term.row(row).cells;
        assert_eq!((cells[39].ch, cells[79].ch), ('│', '│'));
        assert_eq!((cells[1].ch, cells[81].ch), ('L', 'R'));
    }
    let status = &term.row(usize::from(ROWS) - 1).cells;
    assert_eq!(status[0].ch, '\u{e0b6}');
    assert_eq!(status[COLS as usize - 1].ch, '\u{e0b4}');
    let selected = &term.row(4).cells;
    assert_eq!((selected[40].ch, selected[78].ch), ('\u{e0b6}', '\u{e0b4}'));
    assert_eq!(selected[40].style.fg, selected[41].style.bg);
    assert_eq!(selected[78].style.fg, selected[41].style.bg);
    let normal = &term.row(5).cells;
    assert_eq!((normal[40].ch, normal[78].ch), (' ', ' '));
    assert_ne!(selected[42].style.bg, normal[42].style.bg);
    let (baseline, _) = draw_frame(&mut renderer, &term, width, height);
    assert_eq!(renderer.damage(), std::slice::from_ref(&(0..height)));
    let to6 = format!("{}{}", symbols_row(5, false), symbols_row(6, true));
    let to5 = format!("{}{}", symbols_row(6, false), symbols_row(5, true));
    let mut select5 = true;
    let ns = measure(if DEBUG { 2 } else { 8 }, || {
        select5 = !select5;
        let payload = if select5 { &to5 } else { &to6 };
        term.feed(black_box(payload.as_bytes()));
        draw(&mut renderer, &term, width, height);
    });
    let rows = 4 * row_height..6 * row_height;
    assert!(select5);
    assert_eq!(renderer.damage(), std::slice::from_ref(&rows));
    let (checksum, _) = draw_frame(&mut renderer, &term, width, height);
    assert_eq!(checksum, baseline);
    report("symbols_yazi_rows_120x36", ns, checksum);
    let ns = measure(if DEBUG { 2 } else { 4 }, || {
        term.reverse = !term.reverse;
        draw(&mut renderer, &term, width, height);
    });
    assert!(!term.reverse);
    assert_eq!(renderer.damage(), std::slice::from_ref(&(0..height)));
    let (checksum, _) = draw_frame(&mut renderer, &term, width, height);
    assert_eq!(checksum, baseline);
    report("symbols_yazi_full_120x36", ns, checksum);
    let pattern = "\u{e0b6}\u{e0b4}".repeat(usize::from(COLS) / 2);
    let mut half =
        String::from("\x1b[?12l\x1b[?25l\x1b[0m\x1b[2J\x1b[38;2;117;241;250m\x1b[48;2;30;30;46m");
    for row in 1..=usize::from(ROWS) {
        half.push_str(&format!("\x1b[{row};1H{pattern}"));
    }
    half.push_str("\x1b[0m");
    let (mut renderer, mut term, width, height, _) = render_setup_at(1.1);
    term.feed(half.as_bytes());
    for row in 0..usize::from(ROWS) {
        let cells = &term.row(row).cells;
        assert_eq!((cells[0].ch, cells[1].ch), ('\u{e0b6}', '\u{e0b4}'));
        assert!(
            cells
                .iter()
                .all(|cell| matches!(cell.ch, '\u{e0b6}' | '\u{e0b4}'))
        );
    }
    let (baseline, _) = draw_frame(&mut renderer, &term, width, height);
    assert_eq!(renderer.damage(), std::slice::from_ref(&(0..height)));
    let ns = measure(if DEBUG { 2 } else { 4 }, || {
        term.reverse = !term.reverse;
        draw(&mut renderer, &term, width, height);
    });
    assert!(!term.reverse);
    assert_eq!(renderer.damage(), std::slice::from_ref(&(0..height)));
    let (checksum, _) = draw_frame(&mut renderer, &term, width, height);
    assert_eq!(checksum, baseline);
    report("symbols_halfcircle_120x36", ns, checksum);
}

fn varied_text(shift: bool) -> (String, Vec<String>) {
    let colors = [(240, 90, 90), (90, 200, 130), (100, 160, 255)];
    let offset = usize::from(shift);
    let mut ansi = String::from("\x1b[?12l\x1b[?25l\x1b[0m\x1b[2J");
    let (mut rows, mut index) = (Vec::new(), 0usize);
    for row in 0..usize::from(ROWS) {
        ansi.push_str(&format!("\x1b[{};1H", row + 1));
        let mut plain = String::new();
        for group in 0..5 {
            let (r, g, b) = colors[(row * 5 + group + offset) % colors.len()];
            let weight = (((row + group) % 2 == 0) ^ shift) as u8;
            ansi.push_str(&format!("\x1b[{weight};38;2;{r};{g};{b}m"));
            for _ in 0..5 {
                let ch = char::from_u32(0x4e00 + ((index + offset * 450) % 900) as u32).unwrap();
                ansi.push(ch);
                plain.push(ch);
                index += 1;
            }
            ansi.push_str(&format!(" {:04} \x1b[0m", (index * 7 + row * 17) % 10000));
            plain.push_str(&format!(" {:04} ", (index * 7 + row * 17) % 10000));
        }
        rows.push(plain.trim_end().to_owned());
    }
    (ansi, rows)
}

fn check_varied(term: &Terminal, rows: &[String]) {
    assert_eq!(row_text(term.row(0)), rows[0]);
    assert!(term.cursor().is_none());
    let unique: std::collections::BTreeSet<char> = (0..usize::from(ROWS))
        .flat_map(|y| term.row(y).cells.iter().map(|c| c.ch))
        .filter(|c| ('\u{4e00}'..='\u{5183}').contains(c))
        .collect();
    assert_eq!(unique.len(), 900);
}

fn run_scroll(name: &str, frame: &str, rows: &[String], appended: &[String], payloads: &[Vec<u8>]) {
    let (mut renderer, mut term, width, height, _) = render_setup_at(1.1);
    term.feed(frame.as_bytes());
    term.feed(b"\x1b[36;1H");
    assert_eq!(term.ime_anchor(), Some((0, usize::from(ROWS) - 1)));
    assert_eq!(row_text(term.row(0)), rows[0]);
    assert!(term.cursor().is_none());
    let (total, last) = ((WARMUP + ROUNDS) * 2, usize::from(ROWS) - 1);
    assert!(appended.windows(2).all(|p| p[0] != p[1]) && appended[0] != rows[last]);
    let mut index = 0usize;
    let ns = measure(2, || {
        term.feed(black_box(payloads[index].as_slice()));
        index += 1;
        draw(&mut renderer, &term, width, height);
    });
    assert_eq!(index, total);
    let split = last - total;
    assert_eq!(row_text(term.row(0)), rows[total]);
    assert_eq!(row_text(term.row(split)), rows[last]);
    assert_eq!(row_text(term.row(split + 2)), appended[1]);
    assert_eq!(row_text(term.row(last)), appended[total - 1]);
    assert_eq!(renderer.damage(), std::slice::from_ref(&(0..height)));
    let (checksum, _) = draw_frame(&mut renderer, &term, width, height);
    assert_ne!(checksum, 0);
    report(name, ns, checksum);
}

fn scroll_frame(base: &str) -> (String, Vec<String>) {
    let rows: Vec<_> = (0..ROWS as usize)
        .map(|i| format!("{base} {i:04}"))
        .collect();
    let mut frame = String::from("\x1b[?12l\x1b[?25l");
    frame.push_str(&rows.join("\r\n"));
    (frame, rows)
}

fn run_scroll_case(name: &str, base: Option<&str>) {
    let total = (WARMUP + ROUNDS) * 2;
    let (frame, rows) = match base {
        Some(base) => scroll_frame(base),
        None => varied_text(false),
    };
    let (mut appended, mut payloads): (Vec<String>, Vec<Vec<u8>>) = (Vec::new(), Vec::new());
    for i in 0..total {
        if let Some(base) = base {
            let line = format!("{base} p{i:04}");
            payloads.push(format!("\r\n{line}").into_bytes());
            appended.push(line);
        } else {
            let ch = char::from_u32(0x4e00 + ((900 + i * 37) % 900) as u32).unwrap();
            let text = format!("滚动{i:02} {ch} 数字{:04} 文本", i * 13);
            let (r, g, b) = [(240, 90, 90), (90, 200, 130)][i % 2];
            let w = if i % 2 == 0 { 1 } else { 0 };
            payloads.push(format!("\r\n\x1b[{w};38;2;{r};{g};{b}m{text}\x1b[0m").into_bytes());
            appended.push(text);
        }
    }
    run_scroll(name, &frame, &rows, &appended, &payloads);
}

fn run_varied_frames() {
    let (mut renderer, mut term, width, height, _) = render_setup_at(1.1);
    let (frame_a, rows_a) = varied_text(false);
    let (frame_b, rows_b) = varied_text(true);
    term.feed(frame_a.as_bytes());
    check_varied(&term, &rows_a);
    let (baseline, _) = draw_frame(&mut renderer, &term, width, height);
    let mut flip = false;
    let ns = measure(2, || {
        flip = !flip;
        let frame = if flip { &frame_b } else { &frame_a };
        term.feed(black_box(frame.as_bytes()));
        draw(&mut renderer, &term, width, height);
    });
    assert!(!flip);
    assert!(rows_a.iter().zip(&rows_b).all(|(a, b)| a != b));
    assert_eq!(row_text(term.row(0)), rows_a[0]);
    assert_eq!(renderer.damage(), std::slice::from_ref(&(0..height)));
    let (checksum, _) = draw_frame(&mut renderer, &term, width, height);
    assert_eq!(checksum, baseline);
    report("text_cjk_frames_120x36", ns, checksum);
}

#[test]
#[ignore = "manual text rendering benchmark"]
fn benchmark_text() {
    run_scroll_case("text_cjk_scroll_120x36", None);
    run_varied_frames();
    run_scroll_case("text_plain_scroll_120x36", Some(ASCII_TEXT));
    run_scroll_case("text_emoji_scroll_120x36", Some(EMOJI_TEXT));
}
