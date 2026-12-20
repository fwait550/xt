//! Cursor blink and motion-trail state.
//!
//! `Cursor` owns only timing and geometry; it borrows `Terminal` during a
//! sample and returns a self-contained `Frame` for the renderer.

use std::time::{Duration, Instant};

use pangocairo::cairo::{FillRule, Matrix};

use crate::config::CursorConfig;
use crate::model::{CursorShape, TermMode};
use crate::terminal::Terminal;

const TRAIL_TICK: Duration = Duration::from_millis(16);
const TRAIL_ALPHA: f64 = 0.35;

#[derive(Default)]
pub struct Cursor {
    trail: Trail,
    epoch: Option<Instant>,
    alternate: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub shape: Option<CursorShape>,
    pub blink_on: bool,
    pub next: Option<Instant>,
    pub blink_next: Instant,
    trail: Trail,
}

impl Frame {
    pub fn has_trail(&self) -> bool {
        self.trail.motion.is_some()
    }

    pub fn draw_trail(
        &self,
        cr: &pangocairo::cairo::Context,
        head: (f64, f64, f64, f64),
        cell: (f64, f64),
        rgb: u32,
    ) -> Result<(), pangocairo::cairo::Error> {
        let Some(motion) = &self.trail.motion else {
            return Ok(());
        };
        let matrix = motion.current.transform(cell.0, cell.1, head);
        let area = extents(&matrix);

        // Cairo's saved graphics state does not include the current path.
        let saved_path = if cr.has_current_point()? {
            Some(cr.copy_path()?)
        } else {
            None
        };
        cr.save()?;
        let drawn = draw_deformed(cr, motion.current.opacity, matrix, area, head, rgb);
        let restored = cr.restore();
        if let Some(path) = saved_path {
            cr.append_path(&path);
        }
        drawn?;
        restored
    }
}

fn draw_deformed(
    cr: &pangocairo::cairo::Context,
    opacity: f64,
    matrix: Matrix,
    area: (f64, f64, f64, f64),
    head: (f64, f64, f64, f64),
    rgb: u32,
) -> Result<(), pangocairo::cairo::Error> {
    let (area_x, area_y, area_width, area_height) = area;
    let (head_x, head_y, head_width, head_height) = head;
    cr.new_path();
    if area_x < head_x + head_width
        && area_x + area_width > head_x
        && area_y < head_y + head_height
        && area_y + area_height > head_y
    {
        // Keep the actual cursor (and any inverted glyph inside it) intact.
        cr.set_fill_rule(FillRule::EvenOdd);
        cr.rectangle(area_x, area_y, area_width, area_height);
        cr.rectangle(head_x, head_y, head_width, head_height);
        cr.clip();
    }
    cr.transform(matrix);
    cr.rectangle(-1.0, -1.0, 2.0, 2.0);
    let red = f64::from((rgb >> 16) & 0xff) / 255.0;
    let green = f64::from((rgb >> 8) & 0xff) / 255.0;
    let blue = f64::from(rgb & 0xff) / 255.0;
    cr.set_source_rgba(red, green, blue, TRAIL_ALPHA * opacity);
    cr.fill()
}

impl Cursor {
    pub fn sample(
        &mut self,
        term: &Terminal,
        focused: bool,
        composing: bool,
        opts: CursorConfig,
        now: Instant,
    ) -> Frame {
        let alternate = term.mode.contains(TermMode::ALT_SCREEN);
        if self.alternate != alternate {
            self.alternate = alternate;
            self.epoch = None;
            self.trail = Trail::default();
        }

        let cursor = term.cursor();
        let visible = cursor.is_some() && term.view() == 0 && !composing;
        let point = match cursor {
            Some((x, y)) if focused && visible => Some(Point { x, y }),
            _ => None,
        };
        if self.epoch.is_none() || point != self.trail.cursor {
            self.epoch = Some(now);
        }

        let rate = u64::from(opts.blink_rate.max(1));
        let elapsed_ms = now
            .saturating_duration_since(self.epoch.unwrap_or(now))
            .as_millis();
        let phase = (elapsed_ms % u128::from(rate * 2)) as u64;
        let blink_on = phase < rate;
        let blink_wait = Duration::from_millis(rate - phase % rate);
        let blink_next = now + blink_wait;

        let blinking = visible
            && if focused {
                term.cursor_blink
            } else {
                opts.unfocused_blink
            };
        let shape = if focused {
            term.cursor_shape
        } else {
            opts.unfocused_shape.unwrap_or(term.cursor_shape)
        };
        let shape = if !visible || (blinking && !blink_on) {
            None
        } else {
            Some(shape)
        };
        let trail_next = self
            .trail
            .update(now, point, opts.trail_threshold, opts.trail_duration);
        let next = match (blinking, trail_next) {
            (false, None) => None,
            (true, None) => Some(blink_next),
            (false, Some(trail)) => Some(trail),
            (true, Some(trail)) => Some(trail.min(blink_next)),
        };

        Frame {
            shape,
            blink_on,
            next,
            blink_next,
            trail: self.trail.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Point {
    x: usize,
    y: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Trail {
    cursor: Option<Point>,
    motion: Option<Motion>,
}

#[derive(Clone, Debug, PartialEq)]
struct Motion {
    started: Instant,
    start: Deform,
    current: Deform,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Deform {
    x: f64,
    y: f64,
    xx: f64,
    xy: f64,
    yy: f64,
    opacity: f64,
}

impl Default for Deform {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            xx: 0.0,
            xy: 0.0,
            yy: 0.0,
            opacity: 1.0,
        }
    }
}

impl Deform {
    fn sample(self, t: f64) -> Self {
        // Two ease-out curves with a 4:1 initial speed ratio. Unlike a pure
        // exponential, both arrive with zero velocity at the deadline.
        let rear = (1.0 - t) * (1.0 - t);
        let front = rear * rear * rear * rear;
        let center = (rear + front) * 0.5;
        let distance = self.x.abs() + self.y.abs();
        let stretch = if distance == 0.0 {
            0.0
        } else {
            (rear - front) * 0.5 / distance
        };

        // Project each corner onto the travel axis. The nearest corner leads,
        // the opposite one lags, and the other two interpolate between them.
        // Decaying the previous stretch separately keeps the quad convex even
        // through a reversal or a turn while it is still extended.
        Self {
            x: self.x * center,
            y: self.y * center,
            xx: self.xx * front + stretch * self.x * self.x,
            xy: self.xy * front + stretch * self.x * self.y,
            yy: self.yy * front + stretch * self.y * self.y,
            opacity: (1.0 - (1.0 - self.opacity) * front) * (1.0 - t * t),
        }
    }

    // Map a unit square centered at zero to the deformed caret. Keep the
    // original pixel dimensions, including a one-pixel beam or low underline.
    fn transform(self, cell_width: f64, cell_height: f64, head: (f64, f64, f64, f64)) -> Matrix {
        let (x, y, width, height) = head;
        Matrix::new(
            width * 0.5 + self.xx * cell_width,
            self.xy * cell_height,
            self.xy * cell_width,
            height * 0.5 + self.yy * cell_height,
            x + width * 0.5 + self.x * cell_width,
            y + height * 0.5 + self.y * cell_height,
        )
    }
}

impl Trail {
    fn update(
        &mut self,
        now: Instant,
        point: Option<Point>,
        threshold: u16,
        duration_ms: u16,
    ) -> Option<Instant> {
        let Some(to) = point else {
            *self = Self::default();
            return None;
        };
        let from = self.cursor.replace(to)?;
        if duration_ms == 0 {
            self.motion = None;
            return None;
        }

        let duration = Duration::from_millis(u64::from(duration_ms));
        let jump = from.x.abs_diff(to.x).max(from.y.abs_diff(to.y));
        let mut expired = false;
        if let Some(motion) = &mut self.motion {
            let elapsed = now.saturating_duration_since(motion.started);
            if elapsed < duration {
                motion.current = motion
                    .start
                    .sample(elapsed.as_secs_f64() / duration.as_secs_f64());
                if jump == 0 {
                    let wait = (duration - elapsed).min(TRAIL_TICK);
                    return Some(now + wait);
                }
            } else {
                expired = true;
            }
        }
        if expired {
            self.motion = None;
        }
        if self.motion.is_none() && jump <= usize::from(threshold) {
            return None;
        }

        // Rebase the sampled geometry, not the last cursor cell. Small movements
        // can steer a live trail but cannot start one on their own.
        let mut start = self
            .motion
            .as_ref()
            .map_or_else(Deform::default, |motion| motion.current);
        start.x += from.x as f64 - to.x as f64;
        start.y += from.y as f64 - to.y as f64;
        self.motion = Some(Motion {
            started: now,
            start,
            current: start,
        });
        Some(now + duration.min(TRAIL_TICK))
    }
}

fn extents(matrix: &Matrix) -> (f64, f64, f64, f64) {
    let dx = matrix.xx() + matrix.xy().abs();
    let dy = matrix.yy() + matrix.yx().abs();
    let x = (matrix.x0() - dx).floor() - 1.0;
    let y = (matrix.y0() - dy).floor() - 1.0;
    let width = (matrix.x0() + dx).ceil() + 1.0 - x;
    let height = (matrix.y0() + dy).ceil() + 1.0 - y;
    (x, y, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WindowSize;

    fn terminal() -> Terminal {
        Terminal::new(WindowSize {
            num_cols: 20,
            num_lines: 5,
            cell_width: 8,
            cell_height: 16,
        })
    }

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn losing_focus_reveals_outline_clears_trail_and_resets_blink() {
        let mut term = terminal();
        let mut cursor = Cursor::default();
        let base = Instant::now();
        let opts = CursorConfig {
            blink_rate: 50,
            trail_duration: 200,
            ..CursorConfig::default()
        };

        let first = cursor.sample(&term, true, false, opts, base);
        assert_eq!(first.clone(), first);
        assert_eq!(first.shape, Some(CursorShape::Beam));
        assert!(first.blink_on);
        assert_eq!(first.blink_next, at(base, 50));
        assert_eq!(first.next, Some(at(base, 50)));
        assert!(!first.has_trail());

        term.feed(b"\x1b[10C");
        let moving = cursor.sample(&term, true, false, opts, at(base, 10));
        assert!(moving.has_trail());
        assert_eq!(moving.shape, Some(CursorShape::Beam));

        let off = cursor.sample(&term, true, false, opts, at(base, 60));
        assert_eq!(off.shape, None);
        assert!(!off.blink_on);
        assert!(off.has_trail());

        let idle = cursor.sample(&term, false, false, opts, at(base, 61));
        assert_eq!(idle.shape, Some(CursorShape::Hollow));
        assert_eq!(idle.next, None);
        assert!(!idle.has_trail());
        for ms in [111, 161] {
            let idle = cursor.sample(&term, false, false, opts, at(base, ms));
            assert_eq!(idle.shape, Some(CursorShape::Hollow));
            assert_eq!(idle.next, None);
            assert!(!idle.has_trail());
        }

        let back = cursor.sample(&term, true, false, opts, at(base, 162));
        assert_eq!(back.shape, Some(CursorShape::Beam));
        assert!(back.blink_on);
        assert_eq!(back.next, Some(at(base, 212)));
        assert!(!back.has_trail());
    }

    #[test]
    fn unfocused_blink_and_sgr_phase_are_independent() {
        let mut term = terminal();
        term.feed(b"\x1b[?12l");
        let mut cursor = Cursor::default();
        let base = Instant::now();
        let opts = CursorConfig {
            blink_rate: 100,
            unfocused_blink: true,
            unfocused_shape: None,
            ..CursorConfig::default()
        };

        let focused = cursor.sample(&term, true, false, opts, base);
        assert_eq!(focused.shape, Some(CursorShape::Beam));
        assert_eq!(focused.next, None);
        assert!(focused.blink_on);
        assert_eq!(focused.blink_next, at(base, 100));

        let unfocused = cursor.sample(&term, false, false, opts, at(base, 100));
        assert_eq!(unfocused.shape, Some(CursorShape::Beam));
        assert_eq!(unfocused.next, Some(at(base, 200)));
        assert!(unfocused.blink_on);

        let dark = cursor.sample(&term, false, false, opts, at(base, 200));
        assert_eq!(dark.shape, None);
        assert!(!dark.blink_on);
        assert_eq!(dark.blink_next, at(base, 300));
        assert_eq!(dark.next, Some(at(base, 300)));

        term.feed(b"\x1b[?25l");
        let hidden = cursor.sample(&term, true, false, opts, at(base, 350));
        assert_eq!(hidden.shape, None);
        assert_eq!(hidden.next, None);
        assert_eq!(hidden.blink_next, at(base, 400));
        assert!(hidden.blink_on);
    }

    #[test]
    fn composing_hidden_scroll_and_alternate_screen_clear_trail() {
        let opts = CursorConfig {
            blink_rate: 500,
            trail_duration: 200,
            ..CursorConfig::default()
        };
        let base = Instant::now();

        let mut term = terminal();
        let mut cursor = Cursor::default();
        cursor.sample(&term, true, false, opts, base);
        term.feed(b"\x1b[10C");
        assert!(
            cursor
                .sample(&term, true, false, opts, at(base, 10))
                .has_trail()
        );
        let composing = cursor.sample(&term, true, true, opts, at(base, 20));
        assert_eq!(composing.shape, None);
        assert_eq!(composing.next, None);
        assert!(!composing.has_trail());
        assert!(
            !cursor
                .sample(&term, true, false, opts, at(base, 30))
                .has_trail()
        );

        let mut term = terminal();
        let mut cursor = Cursor::default();
        cursor.sample(&term, true, false, opts, base);
        term.feed(b"\x1b[10C");
        assert!(
            cursor
                .sample(&term, true, false, opts, at(base, 10))
                .has_trail()
        );
        term.feed(b"\x1b[?25l");
        let hidden = cursor.sample(&term, true, false, opts, at(base, 20));
        assert_eq!(hidden.shape, None);
        assert_eq!(hidden.next, None);
        assert!(!hidden.has_trail());
        term.feed(b"\x1b[?25h");
        let shown = cursor.sample(&term, true, false, opts, at(base, 30));
        assert_eq!(shown.shape, Some(CursorShape::Beam));
        assert!(!shown.has_trail());

        let mut term = terminal();
        term.feed(b"a\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng");
        let mut cursor = Cursor::default();
        cursor.sample(&term, true, false, opts, base);
        term.feed(b"\x1b[3A");
        assert!(
            cursor
                .sample(&term, true, false, opts, at(base, 10))
                .has_trail()
        );
        term.scroll(1);
        assert_ne!(term.view(), 0);
        let scrolled = cursor.sample(&term, true, false, opts, at(base, 20));
        assert_eq!(scrolled.shape, None);
        assert_eq!(scrolled.next, None);
        assert!(!scrolled.has_trail());
        term.scroll(-10);
        assert_eq!(term.view(), 0);
        let restored = cursor.sample(&term, true, false, opts, at(base, 30));
        assert_eq!(restored.shape, Some(CursorShape::Beam));
        assert!(!restored.has_trail());

        let mut term = terminal();
        let mut cursor = Cursor::default();
        cursor.sample(&term, true, false, opts, base);
        term.feed(b"\x1b[10C");
        assert!(
            cursor
                .sample(&term, true, false, opts, at(base, 10))
                .has_trail()
        );
        term.feed(b"\x1b[?1049h");
        assert!(term.mode.contains(TermMode::ALT_SCREEN));
        let alternate = cursor.sample(&term, true, false, opts, at(base, 20));
        assert_eq!(alternate.shape, Some(CursorShape::Beam));
        assert_eq!(alternate.blink_next, at(base, 520));
        assert!(!alternate.has_trail());
    }

    #[test]
    fn trail_threshold_timing_and_rebasing() {
        let base = Instant::now();
        let mut trail = Trail::default();
        assert_eq!(trail.update(base, Some(Point { x: 4, y: 2 }), 2, 180), None);
        assert_eq!(
            trail.update(at(base, 1), Some(Point { x: 2, y: 4 }), 2, 180),
            None
        );
        assert_eq!(
            trail.update(at(base, 2), Some(Point { x: 1, y: 4 }), 2, 180),
            None
        );
        assert_eq!(
            trail.update(at(base, 3), Some(Point { x: 1, y: 1 }), 2, 180),
            Some(at(base, 19))
        );
        assert_eq!(
            trail.update(at(base, 183), Some(Point { x: 2, y: 1 }), 2, 180),
            None
        );
        assert!(trail.motion.is_none());
        assert_eq!(
            trail.update(at(base, 184), Some(Point { x: 3, y: 1 }), 0, 180),
            Some(at(base, 200))
        );
        assert!(trail.motion.is_some());
    }

    #[test]
    fn trail_motion_stretches_and_settles_by_deadline() {
        let base = Instant::now();
        let mut trail = Trail::default();
        let beam = (80.0, 16.0, 1.0, 16.0);
        let to = Some(Point { x: 10, y: 1 });
        let bounds = |trail: &Trail| {
            trail
                .motion
                .as_ref()
                .map(|motion| extents(&motion.current.transform(8.0, 16.0, beam)))
        };

        assert_eq!(trail.update(base, Some(Point { x: 0, y: 1 }), 2, 100), None);
        assert_eq!(trail.update(at(base, 100), to, 2, 100), Some(at(base, 116)));
        let initial = bounds(&trail).unwrap();
        assert!(initial.0 <= 0.0 && initial.0 + initial.2 < 8.0);
        assert_eq!(trail.update(at(base, 110), to, 2, 100), Some(at(base, 126)));
        let moving = bounds(&trail).unwrap();
        assert!(moving.0 > 0.0 && moving.2 > initial.2 && moving.0 + moving.2 < 80.0);
        assert_eq!(trail.update(at(base, 199), to, 2, 100), Some(at(base, 200)));
        let resting = bounds(&trail).unwrap();
        assert!(resting.0 > 76.0 && resting.2 < moving.2);
        assert_eq!(trail.update(at(base, 200), to, 2, 100), None);
        assert!(bounds(&trail).is_none());
    }

    #[test]
    fn draw_trail_preserves_path_and_excludes_cursor_head() {
        use pangocairo::cairo::{Context, Format, ImageSurface};

        let mut term = terminal();
        let base = Instant::now();
        let opts = CursorConfig {
            blink_rate: 500,
            trail_duration: 100,
            ..CursorConfig::default()
        };
        let mut cursor = Cursor::default();
        let empty = cursor.sample(&term, true, false, opts, base);
        assert!(!empty.has_trail());

        let surface = ImageSurface::create(Format::Rgb24, 64, 16).unwrap();
        let cr = Context::new(&surface).unwrap();
        cr.set_source_rgb(1.0, 0.0, 0.0);
        cr.paint().unwrap();
        cr.rectangle(0.0, 0.0, 2.0, 2.0);
        empty
            .draw_trail(&cr, (56.0, 0.0, 8.0, 16.0), (8.0, 16.0), 0xffffff)
            .unwrap();
        assert!(cr.has_current_point().unwrap());
        cr.new_path();

        term.feed(b"\x1b[7C");
        cursor.sample(&term, true, false, opts, at(base, 1));
        let frame = cursor.sample(&term, true, false, opts, at(base, 51));
        assert!(frame.has_trail());

        let mut before = Vec::new();
        surface
            .with_data(|data| before.extend_from_slice(data))
            .unwrap();
        cr.rectangle(0.0, 0.0, 2.0, 2.0);
        frame
            .draw_trail(&cr, (56.0, 0.0, 8.0, 16.0), (8.0, 16.0), 0xffffff)
            .unwrap();
        assert!(cr.has_current_point().unwrap());
        let stride = surface.stride() as usize;
        surface
            .with_data(|data| {
                let mut outside = 0;
                let mut inside_head = 0;
                for y in 0..16 {
                    for x in 0..64 {
                        let offset = y * stride + x * 4;
                        if data[offset..offset + 4] != before[offset..offset + 4] {
                            if x >= 56 {
                                inside_head += 1;
                            } else {
                                outside += 1;
                            }
                        }
                    }
                }
                assert_eq!(inside_head, 0);
                assert!(outside > 0);
            })
            .unwrap();
    }
}
