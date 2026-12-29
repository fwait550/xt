//! Terminal mouse handling: local selection and clipboard actions, history
//! scrolling, and TUI mouse reporting.

use crate::model::{TermMode, WindowSize};
use crate::terminal::Terminal;
use std::time::{Duration, Instant};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::keyboard::ModifiersState;

const LEFT: u8 = 0;
const MIDDLE: u8 = 1;
const RIGHT: u8 = 2;
const EDGE_DELAY: Duration = Duration::from_millis(120);
const SCROLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_SCROLL_LINES: i32 = 6;
const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(400);

/// Effect requested from the event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    Redraw,
    CopyPrimary(String),
    PastePrimary,
    Write(Vec<u8>),
}

#[derive(Clone, Copy)]
struct Drag {
    anchor: (usize, usize),
    press: (f64, f64),
    active: bool,
    last: (usize, usize),
    autoscroll: Option<(i32, Instant)>,
    moved: bool,
}

#[derive(Clone, Copy)]
struct Click {
    at: Instant,
    position: (f64, f64),
    cell: (usize, usize),
}

/// Mouse state. Coordinates and sizes passed to [`Mouse::handle`] are physical
/// pixels, while selection coordinates are viewport cells.
#[derive(Default)]
pub struct Mouse {
    position: (f64, f64),
    buttons: u8,
    reported: u8,
    drag: Option<Drag>,
    last_click: Option<Click>,
    last_motion: Option<(usize, usize)>,
    wheel: f64,
}

impl Mouse {
    pub fn handle(
        &mut self,
        event: &WindowEvent,
        mods: ModifiersState,
        term: &mut Terminal,
        size: WindowSize,
        origin: (u32, u32),
    ) -> Action {
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                self.position = (position.x, position.y);
                self.moved(self.cell(size, origin), mods, term, size, origin)
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let Some(index) = button_index(*button) else {
                    self.last_click = None;
                    return Action::None;
                };
                let cell = self.cell(size, origin);
                if index == LEFT && *state == ElementState::Pressed {
                    self.left_press(Instant::now(), cell, mods, term, size.cell_height)
                } else {
                    self.button(*state, index, mods, term, cell)
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.last_click = None;
                self.wheel(*delta, mods, term, size, origin)
            }
            WindowEvent::CursorLeft { .. } => {
                term.set_selection_dragging(false);
                self.wheel = 0.0;
                self.drag = None;
                self.last_click = None;
                Action::None
            }
            WindowEvent::Focused(false) => {
                term.set_selection_dragging(false);
                self.buttons = 0;
                self.reported = 0;
                self.drag = None;
                self.last_click = None;
                self.last_motion = None;
                self.wheel = 0.0;
                Action::None
            }
            _ => Action::None,
        }
    }

    pub(crate) fn tick(
        &mut self,
        now: Instant,
        term: &mut Terminal,
        size: WindowSize,
        origin: (u32, u32),
    ) -> (bool, Option<Instant>) {
        let Some(drag) = self.drag.as_mut().filter(|drag| drag.active) else {
            return (false, None);
        };
        if term.selection_bounds().is_none() {
            self.drag = None;
            term.set_selection_dragging(false);
            return (false, None);
        }
        if !drag.moved {
            return (false, None);
        }
        let position = self.position;
        let Some((direction, distance)) = edge_scroll(position.1, size, origin)
            .filter(|&(direction, _)| term.can_scroll_selection(direction))
        else {
            drag.autoscroll = None;
            return (false, None);
        };
        let due = match drag.autoscroll {
            Some((dir, due)) if dir == direction => due,
            _ => {
                let due = now + EDGE_DELAY;
                drag.autoscroll = Some((direction, due));
                return (false, Some(due));
            }
        };
        if now < due {
            return (false, Some(due));
        }
        let column = cell_coord(position.0, origin.0, size.cell_width, size.num_cols);
        let row = if direction > 0 {
            0
        } else {
            usize::from(size.num_lines - 1)
        };
        let delta = direction * scroll_step(distance, size.cell_height);
        if !term.scroll_selection(delta, column, row) {
            drag.autoscroll = None;
            return (false, None);
        }
        drag.last = (column, row);
        let next = term
            .can_scroll_selection(direction)
            .then(|| now + SCROLL_INTERVAL);
        drag.autoscroll = next.map(|due| (direction, due));
        (true, next)
    }

    pub(crate) fn cancel_drag(&mut self) {
        self.drag = None;
        self.last_click = None;
    }

    fn cell(&self, size: WindowSize, origin: (u32, u32)) -> (usize, usize) {
        (
            cell_coord(self.position.0, origin.0, size.cell_width, size.num_cols),
            cell_coord(self.position.1, origin.1, size.cell_height, size.num_lines),
        )
    }

    fn moved(
        &mut self,
        cell: (usize, usize),
        mods: ModifiersState,
        term: &mut Terminal,
        size: WindowSize,
        origin: (u32, u32),
    ) -> Action {
        let mode = term.mode;
        if let Some(drag) = self.drag.as_mut() {
            if drag.active && term.selection_bounds().is_none() {
                self.drag = None;
                term.set_selection_dragging(false);
                return Action::None;
            }
            let outward = cell != drag.anchor
                || match edge_scroll(self.position.1, size, origin) {
                    Some((1, _)) => drag.anchor.1 == 0 && self.position.1 < drag.press.1,
                    Some((-1, _)) => {
                        drag.anchor.1 + 1 == usize::from(size.num_lines)
                            && self.position.1 > drag.press.1
                    }
                    _ => false,
                };
            if !drag.active {
                if !outward {
                    return Action::None;
                }
                term.start_selection(drag.anchor.0, drag.anchor.1);
                term.update_selection(cell.0, cell.1);
                term.set_selection_dragging(true);
                drag.active = true;
                drag.moved = true;
                drag.last = cell;
                self.last_click = None;
                return Action::Redraw;
            }
            if drag.last != cell {
                term.update_selection(cell.0, cell.1);
                drag.last = cell;
                drag.moved = true;
                return Action::Redraw;
            }
            if !drag.moved && outward {
                drag.moved = true;
            }
            return Action::None;
        }

        if self.reported != 0 && mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) {
            let button = 32 + self.reported.trailing_zeros() as u8;
            return self
                .report(button, false, cell, mods, mode)
                .map_or(Action::None, Action::Write);
        }

        if self.buttons == 0 && !mods.shift_key() && mode.contains(TermMode::MOUSE_MOTION) {
            return self
                .report(35, false, cell, mods, mode)
                .map_or(Action::None, Action::Write);
        }

        Action::None
    }

    fn tui_press(
        &mut self,
        index: u8,
        mods: ModifiersState,
        term: &Terminal,
        cell: (usize, usize),
    ) -> Option<Action> {
        if mods.shift_key() || !term.mode.intersects(TermMode::MOUSE_MODE) || self.drag.is_some() {
            return None;
        }
        self.last_click = None;
        match self.report(index, false, cell, mods, term.mode) {
            Some(bytes) => {
                self.reported |= 1 << index;
                Some(Action::Write(bytes))
            }
            None => Some(Action::None),
        }
    }

    fn left_press(
        &mut self,
        now: Instant,
        cell: (usize, usize),
        mods: ModifiersState,
        term: &mut Terminal,
        cell_height: u16,
    ) -> Action {
        let mask = 1 << LEFT;
        let was_down = self.buttons & mask != 0;
        self.buttons |= mask;
        term.clear_selection();
        if let Some(action) = self.tui_press(LEFT, mods, term, cell) {
            if matches!(action, Action::Write(_)) {
                term.start_reported_selection(cell.0, cell.1);
            }
            return action;
        }
        if was_down {
            self.last_click = None;
        }
        let double = self.last_click.is_some_and(|click| {
            now.saturating_duration_since(click.at) <= DOUBLE_CLICK_INTERVAL
                && (click.cell == cell
                    || (click.cell.1 == cell.1
                        && within_click_radius(click.position, self.position, cell_height)))
        });
        let active = if double {
            self.last_click = None;
            term.start_word_selection(cell.0, cell.1);
            let active = term.selection_bounds().is_some();
            term.set_selection_dragging(active);
            active
        } else {
            self.last_click = Some(Click {
                at: now,
                position: self.position,
                cell,
            });
            false
        };
        self.drag = Some(Drag {
            anchor: cell,
            press: self.position,
            active,
            last: cell,
            autoscroll: None,
            moved: false,
        });
        Action::Redraw
    }

    fn button(
        &mut self,
        state: ElementState,
        index: u8,
        mods: ModifiersState,
        term: &mut Terminal,
        cell: (usize, usize),
    ) -> Action {
        let mask = 1 << index;
        if index != LEFT {
            self.last_click = None;
        }
        match state {
            ElementState::Released => {
                if index == LEFT {
                    term.set_selection_dragging(false);
                }
                if self.buttons & mask == 0 {
                    return Action::None;
                }
                self.buttons &= !mask;
                if self.reported & mask != 0 {
                    self.reported &= !mask;
                    self.last_click = None;
                    if index == LEFT {
                        term.finish_reported_selection(cell.0, cell.1);
                    }
                    return self
                        .report(index, true, cell, mods, term.mode)
                        .map_or(Action::None, Action::Write);
                }
                if index == LEFT && self.drag.take().is_some_and(|drag| drag.active) {
                    self.last_click = None;
                    if let Some(text) = term.selection_text().filter(|text| !text.is_empty()) {
                        term.remember_selection(&text);
                        return Action::CopyPrimary(text);
                    }
                }
                Action::None
            }
            ElementState::Pressed => {
                self.buttons |= mask;
                // A client that opted into paste events can consume PRIMARY even
                // when it is tracking the mouse for its own text selections.
                if index == MIDDLE && term.paste_events && mods.is_empty() {
                    return Action::PastePrimary;
                }
                if let Some(action) = self.tui_press(index, mods, term, cell) {
                    return action;
                }
                if index == MIDDLE {
                    Action::PastePrimary
                } else {
                    Action::None
                }
            }
        }
    }

    fn wheel(
        &mut self,
        delta: MouseScrollDelta,
        mods: ModifiersState,
        term: &mut Terminal,
        size: WindowSize,
        origin: (u32, u32),
    ) -> Action {
        let dy = match delta {
            MouseScrollDelta::LineDelta(_, y) => f64::from(y),
            MouseScrollDelta::PixelDelta(position) => {
                if size.cell_height == 0 {
                    return Action::None;
                }
                position.y / f64::from(size.cell_height)
            }
        };
        if !dy.is_finite() || dy == 0.0 {
            return Action::None;
        }
        let total = self.wheel + dy;
        if !total.is_finite() {
            self.wheel = 0.0;
            return Action::None;
        }
        self.wheel = total;
        let count = self.wheel.abs().min(32.0).floor() as usize;
        if count == 0 {
            return Action::None;
        }
        let up = self.wheel > 0.0;
        self.wheel %= 1.0;
        let cell = self.cell(size, origin);
        let mode = term.mode;
        if self.drag.is_some_and(|drag| drag.active) && term.selection_bounds().is_none() {
            self.drag = None;
            term.set_selection_dragging(false);
        }

        if mode.intersects(TermMode::MOUSE_MODE) && !mods.shift_key() {
            let button = if up { 64 } else { 65 };
            let mut bytes = Vec::new();
            for _ in 0..count {
                if let Some(report) = self.report(button, false, cell, mods, mode) {
                    bytes.extend(report);
                }
            }
            return if bytes.is_empty() {
                Action::None
            } else {
                Action::Write(bytes)
            };
        }

        if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
            let arrow: &[u8] = match (up, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => b"\x1bOA",
                (false, true) => b"\x1bOB",
                (true, false) => b"\x1b[A",
                (false, false) => b"\x1b[B",
            };
            let mut bytes = Vec::with_capacity(arrow.len() * count * 3);
            for _ in 0..count * 3 {
                bytes.extend_from_slice(arrow);
            }
            return Action::Write(bytes);
        }

        let lines = (count * 3) as i32;
        let delta = if up { lines } else { -lines };
        if let Some(drag) = self.drag.as_mut().filter(|drag| drag.active)
            && term.scroll_selection(delta, cell.0, cell.1)
        {
            drag.last = cell;
            return Action::Redraw;
        }
        term.scroll(delta);
        Action::Redraw
    }

    fn report(
        &mut self,
        button: u8,
        release: bool,
        cell: (usize, usize),
        mods: ModifiersState,
        mode: TermMode,
    ) -> Option<Vec<u8>> {
        if (32..64).contains(&button) && self.last_motion == Some(cell) {
            return None;
        }
        self.last_motion = Some(cell);
        encode_mouse(button, release, cell, mods, mode)
    }
}

fn cell_coord(position: f64, origin: u32, cell: u16, count: u16) -> usize {
    if cell == 0 || count == 0 {
        return 0;
    }
    let offset = (position - f64::from(origin)).max(0.0);
    let index = (offset / f64::from(cell)).floor();
    index.min(f64::from(count - 1)) as usize
}

fn edge_scroll(y: f64, size: WindowSize, origin: (u32, u32)) -> Option<(i32, f64)> {
    if size.num_lines == 0 || size.cell_height == 0 || !y.is_finite() {
        return None;
    }
    let top = f64::from(origin.1);
    let height = f64::from(size.cell_height);
    let lines = f64::from(size.num_lines);
    let upper = top + height * 0.5;
    let lower = top + (lines - 0.5) * height;
    if y < upper {
        Some((1, upper - y))
    } else if y >= lower {
        Some((-1, y - lower))
    } else {
        None
    }
}

fn scroll_step(distance: f64, cell_height: u16) -> i32 {
    if !distance.is_finite() || distance <= 0.0 || cell_height == 0 {
        return 1;
    }
    let extra = (distance / f64::from(cell_height)).floor();
    (1.0 + extra).min(f64::from(MAX_SCROLL_LINES)) as i32
}

fn within_click_radius(a: (f64, f64), b: (f64, f64), cell_height: u16) -> bool {
    if cell_height == 0
        || !a.0.is_finite()
        || !a.1.is_finite()
        || !b.0.is_finite()
        || !b.1.is_finite()
    {
        return false;
    }
    let dx = a.0 - b.0;
    let dy = a.1 - b.1;
    let radius = 0.5 * f64::from(cell_height);
    dx * dx + dy * dy <= radius * radius
}

fn button_index(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(LEFT),
        MouseButton::Middle => Some(MIDDLE),
        MouseButton::Right => Some(RIGHT),
        _ => None,
    }
}

fn encode_mouse(
    button: u8,
    release: bool,
    (x, y): (usize, usize),
    mods: ModifiersState,
    mode: TermMode,
) -> Option<Vec<u8>> {
    if !mode.intersects(TermMode::MOUSE_MODE) {
        return None;
    }
    let flags = (u8::from(mods.shift_key()) * 4)
        | (u8::from(mods.alt_key()) * 8)
        | (u8::from(mods.control_key()) * 16);
    let code = button + flags;
    if mode.contains(TermMode::SGR_MOUSE) {
        let final_byte = if release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{};{}{final_byte}", x + 1, y + 1).into_bytes());
    }

    let legacy = 32 + if release { 3 + flags } else { code };
    if mode.contains(TermMode::UTF8_MOUSE) {
        let mut bytes = vec![0x1b, b'[', b'M', legacy];
        for value in [x + 33, y + 33] {
            let ch = char::from_u32(value as u32)?;
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
        return Some(bytes);
    }

    if x >= 223 || y >= 223 {
        return None;
    }
    Some(vec![
        0x1b,
        b'[',
        b'M',
        legacy,
        (x + 33) as u8,
        (y + 33) as u8,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::Terminal;
    use winit::dpi::PhysicalPosition;
    use winit::event::{DeviceId, ElementState, MouseButton, MouseScrollDelta, TouchPhase};

    const ORIGIN: (u32, u32) = (12, 8);

    struct Harness {
        mouse: Mouse,
        term: Terminal,
        size: WindowSize,
        now: Instant,
    }

    impl Harness {
        fn new(cols: u16, lines: u16) -> Self {
            let size = WindowSize {
                num_cols: cols,
                num_lines: lines,
                cell_width: 10,
                cell_height: 20,
            };
            Self {
                mouse: Mouse::default(),
                term: Terminal::new(size),
                size,
                now: Instant::now(),
            }
        }

        fn act(&mut self, event: &WindowEvent, mods: ModifiersState) -> Action {
            self.mouse
                .handle(event, mods, &mut self.term, self.size, ORIGIN)
        }

        fn press_left_at(&mut self, now: Instant, mods: ModifiersState) -> Action {
            self.now = now;
            let cell = self.mouse.cell(self.size, ORIGIN);
            self.mouse
                .left_press(now, cell, mods, &mut self.term, self.size.cell_height)
        }

        fn feed(&mut self, bytes: &[u8]) {
            self.term.feed(bytes);
        }

        fn move_to(&mut self, col: usize, row: usize, mods: ModifiersState) -> Action {
            let event = at(col, row, self.size);
            self.act(&event, mods)
        }

        fn move_px(&mut self, x: f64, y: f64, mods: ModifiersState) -> Action {
            self.act(&cursor_event(x, y), mods)
        }

        fn press(&mut self, button: MouseButton, mods: ModifiersState) -> Action {
            if button == MouseButton::Left {
                self.now += Duration::from_secs(1);
                self.press_left_at(self.now, mods)
            } else {
                self.act(&button_event(button, true), mods)
            }
        }

        fn release(&mut self, button: MouseButton, mods: ModifiersState) -> Action {
            self.act(&button_event(button, false), mods)
        }

        fn wheel(&mut self, y: f32, mods: ModifiersState) -> Action {
            self.act(&wheel_event(y), mods)
        }

        fn pixel_wheel(&mut self, y: f64, mods: ModifiersState) -> Action {
            self.act(&pixel_wheel_event(y), mods)
        }

        fn tick(&mut self, now: Instant) -> (bool, Option<Instant>) {
            self.mouse.tick(now, &mut self.term, self.size, ORIGIN)
        }

        fn cursor_left(&mut self, mods: ModifiersState) -> Action {
            self.act(
                &WindowEvent::CursorLeft {
                    device_id: DeviceId::dummy(),
                },
                mods,
            )
        }
    }

    fn at(col: usize, row: usize, size: WindowSize) -> WindowEvent {
        let x = f64::from(ORIGIN.0) + (col as f64 + 0.5) * f64::from(size.cell_width);
        let y = f64::from(ORIGIN.1) + (row as f64 + 0.5) * f64::from(size.cell_height);
        cursor_event(x, y)
    }

    fn cursor_event(x: f64, y: f64) -> WindowEvent {
        WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: PhysicalPosition::new(x, y),
        }
    }

    fn button_event(button: MouseButton, pressed: bool) -> WindowEvent {
        WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state: if pressed {
                ElementState::Pressed
            } else {
                ElementState::Released
            },
            button,
        }
    }

    fn wheel_event(y: f32) -> WindowEvent {
        WindowEvent::MouseWheel {
            device_id: DeviceId::dummy(),
            delta: MouseScrollDelta::LineDelta(0.0, y),
            phase: TouchPhase::Moved,
        }
    }

    fn pixel_wheel_event(y: f64) -> WindowEvent {
        WindowEvent::MouseWheel {
            device_id: DeviceId::dummy(),
            delta: MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, y)),
            phase: TouchPhase::Moved,
        }
    }

    #[test]
    fn selection_requires_motion_and_extracts_both_directions() {
        let mut h = Harness::new(6, 1);
        h.feed(b"hello");
        let n = ModifiersState::empty();

        assert_eq!(h.move_to(0, 0, n), Action::None);
        assert_eq!(h.press(MouseButton::Left, n), Action::Redraw);
        assert_eq!(h.move_to(0, 0, n), Action::None);
        assert_eq!(h.release(MouseButton::Left, n), Action::None);
        assert_eq!(h.term.selection_text(), None);

        h.move_to(0, 0, n);
        assert_eq!(h.press(MouseButton::Left, n), Action::Redraw);
        assert_eq!(h.move_to(4, 0, n), Action::Redraw);
        assert_eq!(h.move_to(4, 0, n), Action::None);
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::CopyPrimary("hello".into())
        );

        h.move_to(4, 0, n);
        assert_eq!(h.press(MouseButton::Left, n), Action::Redraw);
        assert_eq!(h.move_to(0, 0, n), Action::Redraw);
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::CopyPrimary("hello".into())
        );
    }

    #[test]
    fn selection_uses_origin_cell_geometry_and_clamps_to_viewport() {
        let mut h = Harness::new(4, 2);
        h.feed(b"abcd\r\nefgh");
        let n = ModifiersState::empty();
        let left = f64::from(ORIGIN.0) + 10.0;
        let top = f64::from(ORIGIN.1);

        assert_eq!(h.move_px(left, top, n), Action::None);
        h.press(MouseButton::Left, n);
        assert_eq!(h.move_px(left + 1000.0, top + 1000.0, n), Action::Redraw);
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::CopyPrimary("bcd\nefgh".into())
        );

        assert_eq!(h.move_px(0.0, 0.0, n), Action::None);
        h.press(MouseButton::Left, n);
        assert_eq!(h.move_to(1, 0, n), Action::Redraw);
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::CopyPrimary("ab".into())
        );
    }

    #[test]
    fn shift_route_survives_shift_changes_in_both_directions() {
        let mut h = Harness::new(8, 2);
        h.feed(b"abc\x1b[?1002h\x1b[?1006h");
        let n = ModifiersState::empty();
        let s = ModifiersState::SHIFT;

        h.move_to(0, 0, n);
        assert_eq!(
            h.press(MouseButton::Left, n),
            Action::Write(b"\x1b[<0;1;1M".to_vec())
        );
        assert_eq!(h.move_to(1, 0, s), Action::Write(b"\x1b[<36;2;1M".to_vec()));
        assert_eq!(h.move_to(1, 0, s), Action::None);
        assert_eq!(
            h.release(MouseButton::Left, s),
            Action::Write(b"\x1b[<4;2;1m".to_vec())
        );

        h.move_to(2, 0, s);
        assert_eq!(h.press(MouseButton::Left, s), Action::Redraw);
        assert_eq!(h.move_to(0, 0, n), Action::Redraw);
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::CopyPrimary("abc".into())
        );

        assert_eq!(h.press(MouseButton::Right, s), Action::None);
        assert_eq!(h.release(MouseButton::Right, n), Action::None);
    }

    #[test]
    fn reported_drag_copies_visible_text_without_taking_over_the_mouse() {
        let mut h = Harness::new(12, 2);
        let n = ModifiersState::empty();
        h.feed("\x1b[?1049h\x1b[?1002h\x1b[?1006hab界cd".as_bytes());
        h.move_to(4, 0, n);
        assert_eq!(
            h.press(MouseButton::Left, n),
            Action::Write(b"\x1b[<0;5;1M".to_vec())
        );
        assert_eq!(h.move_to(1, 0, n), Action::Write(b"\x1b[<32;2;1M".to_vec()));
        assert_eq!(h.term.copy_selection_text(), None);
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::Write(b"\x1b[<0;2;1m".to_vec())
        );
        assert_eq!(h.term.selection_bounds(), None);
        assert_eq!(h.term.selection_text(), None);
        h.feed(b"\x1b[2J\x1b[Hredrawn");
        assert_eq!(h.term.copy_selection_text().as_deref(), Some("b界c"));
        h.press(MouseButton::Left, n);
        h.release(MouseButton::Left, n);
        assert_eq!(h.term.copy_selection_text(), None, "a click is not a drag");
    }

    #[test]
    fn reported_drag_prefers_the_tuis_logical_selection_over_screen_cells() {
        for target in ["p", "c"] {
            let mut h = Harness::new(12, 2);
            let n = ModifiersState::empty();
            h.feed(b"\x1b[?1002h1 first\r\n2 next");
            h.move_to(2, 0, n);
            h.press(MouseButton::Left, n);
            h.move_to(5, 1, n);
            h.release(MouseButton::Left, n);
            assert_eq!(
                h.term.copy_selection_text().as_deref(),
                Some("first\n2 next")
            );
            h.feed(format!("\x1b]52;{target};Zmlyc3QKbmV4dA==\x07").as_bytes());
            assert_eq!(h.term.copy_selection_text().as_deref(), Some("first\nnext"));
            assert_eq!(h.term.selection_bounds(), None);
            h.feed(b"\x1b[?1002l");
            assert_eq!(h.term.copy_selection_text(), None);
        }
    }

    #[test]
    fn reported_drag_cannot_cross_screen_switch_or_override_a_local_selection() {
        let mut h = Harness::new(12, 2);
        let n = ModifiersState::empty();
        let s = ModifiersState::SHIFT;
        h.feed(b"\x1b[?1002h");
        h.move_to(0, 0, n);
        h.press(MouseButton::Left, n);
        h.feed(b"\x1b[?1049hother");
        h.move_to(4, 0, n);
        h.release(MouseButton::Left, n);
        assert_eq!(h.term.copy_selection_text(), None);
        h.press(MouseButton::Left, s);
        h.move_to(0, 0, s);
        assert_eq!(
            h.release(MouseButton::Left, s),
            Action::CopyPrimary("other".into())
        );
        h.feed(b"\x1b]52;p;eGg=\x07\x1b[2J");
        assert_eq!(h.term.copy_selection_text().as_deref(), Some("other"));
    }

    #[test]
    fn middle_button_pastes_or_reports_according_to_shift() {
        let mut h = Harness::new(4, 1);
        let n = ModifiersState::empty();
        assert_eq!(h.press(MouseButton::Middle, n), Action::PastePrimary);
        assert_eq!(h.release(MouseButton::Middle, n), Action::None);

        h.feed(b"\x1b[?1000h\x1b[?1006h");
        h.move_to(1, 0, n);
        assert_eq!(
            h.press(MouseButton::Middle, n),
            Action::Write(b"\x1b[<1;2;1M".to_vec())
        );
        assert_eq!(
            h.release(MouseButton::Middle, n),
            Action::Write(b"\x1b[<1;2;1m".to_vec())
        );
        assert_eq!(
            h.press(MouseButton::Middle, ModifiersState::SHIFT),
            Action::PastePrimary
        );
        assert_eq!(
            h.release(MouseButton::Middle, ModifiersState::SHIFT),
            Action::None
        );
        h.feed(b"\x1b[?5522h");
        assert_eq!(h.press(MouseButton::Middle, n), Action::PastePrimary);
        assert_eq!(h.release(MouseButton::Middle, n), Action::None);
        h.feed(b"\x1b[?5522l");
        assert!(matches!(h.press(MouseButton::Middle, n), Action::Write(_)));
        assert!(matches!(
            h.release(MouseButton::Middle, n),
            Action::Write(_)
        ));
    }

    #[test]
    fn sgr_priority_hover_and_legacy_boundaries() {
        let mut h = Harness::new(4, 1);
        h.feed(b"\x1b[?1000h");
        let n = ModifiersState::empty();
        h.move_to(0, 0, n);
        assert_eq!(
            h.press(MouseButton::Left, n),
            Action::Write(b"\x1b[M !!".to_vec())
        );
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::Write(b"\x1b[M#!!".to_vec())
        );

        h.feed(b"\x1b[?1006h");
        assert_eq!(
            h.press(MouseButton::Left, n),
            Action::Write(b"\x1b[<0;1;1M".to_vec())
        );
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::Write(b"\x1b[<0;1;1m".to_vec())
        );

        h.feed(b"\x1b[?1003h");
        assert_eq!(h.move_to(3, 0, n), Action::Write(b"\x1b[<35;4;1M".to_vec()));
        assert_eq!(h.move_to(3, 0, n), Action::None);
        assert_eq!(h.move_to(2, 0, ModifiersState::SHIFT), Action::None);

        let mut wide = Harness::new(300, 1);
        wide.feed(b"\x1b[?1000h");
        wide.move_px(
            f64::from(ORIGIN.0) + 250.0 * f64::from(wide.size.cell_width),
            f64::from(ORIGIN.1),
            n,
        );
        assert_eq!(wide.press(MouseButton::Left, n), Action::None);
        wide.feed(b"\x1b[?1006h");
        assert_eq!(wide.release(MouseButton::Left, n), Action::None);
    }

    #[test]
    fn wheel_scrolls_alt_screen_or_reports_to_mouse_mode() {
        let mut h = Harness::new(6, 2);
        let n = ModifiersState::empty();
        h.feed(b"\x1b[?1049h");
        assert_eq!(h.wheel(1.0, n), Action::Write(b"\x1b[A".repeat(3)));
        assert_eq!(h.wheel(-2.0, n), Action::Write(b"\x1b[B".repeat(6)));
        h.feed(b"\x1b[?1h");
        assert_eq!(h.wheel(1.0, n), Action::Write(b"\x1bOA".repeat(3)));

        h.feed(b"\x1b[?1000h\x1b[?1006h");
        h.move_to(2, 1, n);
        assert_eq!(h.wheel(1.0, n), Action::Write(b"\x1b[<64;3;2M".to_vec()));
        assert_eq!(
            h.wheel(-2.0, ModifiersState::CONTROL),
            Action::Write(b"\x1b[<81;3;2M\x1b[<81;3;2M".to_vec())
        );
        assert_eq!(
            h.wheel(1.0, ModifiersState::SHIFT),
            Action::Write(b"\x1bOA".repeat(3))
        );
    }

    #[test]
    fn history_wheel_scrolls_three_lines() {
        let mut h = Harness::new(4, 2);
        h.feed(b"1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7");
        let n = ModifiersState::empty();

        assert_eq!(h.wheel(1.0, n), Action::Redraw);
        h.move_to(0, 0, n);
        h.press(MouseButton::Left, n);
        h.move_to(1, 0, n);
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::CopyPrimary("3".into())
        );
    }

    #[test]
    fn wheel_accumulates_fractional_and_pixel_deltas() {
        let mut h = Harness::new(4, 2);
        let n = ModifiersState::empty();
        assert_eq!(h.wheel(0.5, n), Action::None);
        assert_eq!(h.wheel(0.5, n), Action::Redraw);
        assert_eq!(h.wheel(-0.25, n), Action::None);
        assert_eq!(h.pixel_wheel(5.0, n), Action::None);
        assert_eq!(h.pixel_wheel(25.0, n), Action::Redraw);
        assert_eq!(h.wheel(0.0, n), Action::None);
    }

    #[test]
    fn focus_loss_resets_transient_state() {
        let mut h = Harness::new(4, 1);
        h.feed(b"abcd");
        let n = ModifiersState::empty();
        let lost = WindowEvent::Focused(false);

        h.move_to(0, 0, n);
        h.press(MouseButton::Left, n);
        h.move_to(2, 0, n);
        assert_eq!(h.act(&lost, n), Action::None);
        assert_eq!(h.move_to(3, 0, n), Action::None);
        assert_eq!(h.release(MouseButton::Left, n), Action::None);

        h.feed(b"\x1b[?1002h\x1b[?1006h");
        h.press(MouseButton::Left, n);
        assert_eq!(h.act(&lost, n), Action::None);
        assert_eq!(h.release(MouseButton::Left, n), Action::None);
        assert_eq!(
            h.press(MouseButton::Left, n),
            Action::Write(b"\x1b[<0;4;1M".to_vec())
        );
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::Write(b"\x1b[<0;4;1m".to_vec())
        );
    }

    #[test]
    fn edge_drag_waits_steps_and_stops_at_limit() {
        let mut h = Harness::new(5, 2);
        h.feed(b"abcde\r\nfghij\r\nklmno\r\npqrst");
        let n = ModifiersState::empty();
        let t0 = Instant::now();
        let x = f64::from(ORIGIN.0) + 25.0;
        h.move_to(2, 1, n);
        h.press(MouseButton::Left, n);
        assert_eq!(h.move_px(x, f64::from(ORIGIN.1) + 5.0, n), Action::Redraw);
        assert_eq!(h.term.selection_text().as_deref(), Some("mno\npqr"));
        let due = h.tick(t0).1.expect("edge deadline");
        let delay = due.duration_since(t0);
        assert!((Duration::from_millis(100)..=Duration::from_millis(150)).contains(&delay));
        assert_eq!(h.tick(t0 + Duration::from_millis(50)).1, Some(due));
        let next = h.tick(due).1.expect("repeat deadline");
        assert_eq!(next.duration_since(due), Duration::from_millis(50));
        assert_eq!(h.term.selection_text().as_deref(), Some("hij\nklmno\npqr"));
        assert_eq!(h.tick(next).1, None);
        assert_eq!(h.tick(t0 + Duration::from_secs(1)), (false, None));
        assert_eq!(h.term.view(), 2);
        assert_eq!(
            h.term.selection_text().as_deref(),
            Some("cde\nfghij\nklmno\npqr")
        );
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::CopyPrimary("cde\nfghij\nklmno\npqr".into())
        );
    }

    #[test]
    fn same_cell_edge_drag_activates_but_click_and_return_stop() {
        let mut h = Harness::new(5, 2);
        h.feed(b"abcde\r\nfghij\r\nklmno\r\npqrst");
        let n = ModifiersState::empty();
        let t0 = Instant::now();
        let x = f64::from(ORIGIN.0) + 25.0;
        let top = f64::from(ORIGIN.1);
        h.move_to(2, 0, n);
        h.press(MouseButton::Left, n);
        assert_eq!(h.tick(t0), (false, None));
        assert_eq!(h.term.selection_text(), None);
        assert_eq!(h.move_px(x, 0.0, n), Action::Redraw);
        let due = h.tick(t0).1.expect("deadline");
        h.tick(due);
        assert_eq!(h.term.selection_text().as_deref(), Some("hij\nklm"));
        let t1 = due + Duration::from_secs(1);
        assert_eq!(h.move_px(x, top + 15.0, n), Action::None);
        assert_eq!(h.tick(t1), (false, None));
        assert_eq!(h.move_px(x, 0.0, n), Action::None);
        let due = h.tick(t1).1.expect("restarted deadline");
        assert_eq!(due.duration_since(t1), Duration::from_millis(120));
        h.tick(due);
        assert_eq!(h.term.view(), 2);
        let mut click = Harness::new(5, 2);
        click.feed(b"abcde\r\nfghij\r\nklmno\r\npqrst");
        click.move_px(x, top + 5.0, n);
        click.press(MouseButton::Left, n);
        assert_eq!(click.tick(t0), (false, None));
        assert_eq!(click.term.selection_text(), None);
        assert_eq!(click.release(MouseButton::Left, n), Action::None);
    }

    #[test]
    fn autoscroll_caps_reverses_and_stops_on_cancel() {
        let mut h = Harness::new(4, 2);
        h.feed(b"0\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8\r\n9");
        let n = ModifiersState::empty();
        let t0 = Instant::now();
        let x = f64::from(ORIGIN.0) + 5.0;
        let top = f64::from(ORIGIN.1);
        h.move_to(0, 1, n);
        h.press(MouseButton::Left, n);
        h.move_px(x, top - 200.0, n);
        let due = h.tick(t0).1.expect("deadline");
        let next = h.tick(due).1.expect("repeat deadline");
        assert_eq!(h.term.view(), 6);
        let back = next + Duration::from_millis(10);
        h.move_px(x, top + 35.0, n);
        let reverse = h.tick(back).1.expect("reverse deadline");
        assert_eq!(reverse.duration_since(back), Duration::from_millis(120));
        let next = h.tick(reverse).1.expect("down repeat");
        assert_eq!(h.term.view(), 5);
        h.cursor_left(n);
        assert_eq!(h.tick(next), (false, None));
        h.release(MouseButton::Left, n);
        h.move_to(0, 1, n);
        h.press(MouseButton::Left, n);
        h.move_px(x, top + 35.0, n);
        let due = h.tick(t0).1.expect("deadline");
        h.act(&WindowEvent::Focused(false), n);
        assert_eq!(h.tick(due), (false, None));
        assert_eq!(h.term.view(), 5);
        h.move_to(0, 1, n);
        h.press(MouseButton::Left, n);
        h.move_px(x, top + 35.0, n);
        let due = h.tick(t0).1.expect("deadline");
        h.term.clear_selection();
        assert_eq!(h.tick(due), (false, None));
        assert_eq!(h.move_px(x + 5.0, top + 35.0, n), Action::None);
        assert_eq!(h.term.selection_text(), None);
        assert_eq!(h.term.view(), 5);
    }

    #[test]
    fn shift_drag_wheel_and_reporting_stay_compatible() {
        let mut h = Harness::new(5, 2);
        h.feed(b"line0\r\nline1\r\nline2\r\nline3\r\nline4\r\nline5\r\nline6\r\nline7");
        let n = ModifiersState::empty();
        let s = ModifiersState::SHIFT;
        let t0 = Instant::now();
        let x = f64::from(ORIGIN.0) + 5.0;
        let top = f64::from(ORIGIN.1) + 5.0;
        h.feed(b"\x1b[?1002h\x1b[?1006h");
        h.move_to(0, 0, n);
        assert_eq!(
            h.press(MouseButton::Left, n),
            Action::Write(b"\x1b[<0;1;1M".to_vec())
        );
        assert_eq!(h.move_px(x, top, n), Action::None);
        assert_eq!(h.tick(t0), (false, None));
        assert_eq!(h.term.view(), 0);
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::Write(b"\x1b[<0;1;1m".to_vec())
        );

        h.move_to(0, 1, s);
        h.press(MouseButton::Left, s);
        assert_eq!(h.move_px(x, top, s), Action::Redraw);
        let due = h.tick(t0).1.expect("deadline");
        assert_eq!(due.duration_since(t0), Duration::from_millis(120));
        assert_eq!(h.wheel(1.0, s), Action::Redraw);
        assert_eq!(h.term.view(), 3);
        let text = h.term.selection_text().expect("selection");
        assert_eq!(h.wheel(1.0, n), Action::Write(b"\x1b[<64;1;1M".to_vec()));
        assert_eq!(h.term.view(), 3);
        assert_eq!(h.release(MouseButton::Left, n), Action::CopyPrimary(text));
    }

    #[test]
    fn single_row_alt_screen_and_invalid_geometry_are_safe() {
        let mut h = Harness::new(4, 1);
        h.feed(b"0\r\n1\r\n2");
        let n = ModifiersState::empty();
        let t0 = Instant::now();
        let x = f64::from(ORIGIN.0) + 5.0;
        let top = f64::from(ORIGIN.1);
        h.move_px(x, top + 10.0, n);
        h.press(MouseButton::Left, n);
        assert_eq!(h.tick(t0), (false, None));
        assert_eq!(h.move_px(x, top + 5.0, n), Action::Redraw);
        let due = h.tick(t0).1.expect("deadline");
        h.tick(due);
        assert_eq!(h.term.view(), 1);
        let back = due + Duration::from_millis(10);
        assert_eq!(h.move_px(x, top + 15.0, n), Action::None);
        let reverse = h.tick(back).1.expect("reverse deadline");
        assert_eq!(reverse.duration_since(back), Duration::from_millis(120));
        h.tick(reverse);
        assert_eq!(h.term.view(), 0);

        let mut alt = Harness::new(4, 2);
        alt.feed(b"0\r\n1\r\n2\r\n3\x1b[?1049h");
        alt.move_to(0, 1, n);
        alt.press(MouseButton::Left, n);
        alt.move_px(x, top + 5.0, n);
        assert_eq!(alt.tick(t0), (false, None));

        let size = |lines, height| WindowSize {
            num_cols: 4,
            num_lines: lines,
            cell_width: 10,
            cell_height: height,
        };
        assert_eq!(edge_scroll(10.0, size(0, 20), ORIGIN), None);
        assert_eq!(edge_scroll(10.0, size(2, 0), ORIGIN), None);
        assert_eq!(edge_scroll(f64::NAN, size(2, 20), ORIGIN), None);
    }

    #[test]
    fn double_click_selects_word_and_release_copies() {
        let mut h = Harness::new(13, 1);
        h.feed(b"hello world x");
        let n = ModifiersState::empty();
        let t0 = Instant::now();
        let x = f64::from(ORIGIN.0) + 65.0;
        let y = f64::from(ORIGIN.1) + 10.0;
        h.move_px(x, y, n);
        assert_eq!(h.press_left_at(t0, n), Action::Redraw);
        assert_eq!(h.release(MouseButton::Left, n), Action::None);
        assert_eq!(h.term.selection_text(), None);
        let t1 = t0 + Duration::from_millis(100);
        assert_eq!(h.press_left_at(t1, n), Action::Redraw);
        assert_eq!(h.term.selection_text().as_deref(), Some("world"));
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::CopyPrimary("world".into())
        );

        let t2 = t1 + Duration::from_secs(1);
        click(&mut h, t2, n);
        let t3 = t2 + DOUBLE_CLICK_INTERVAL + Duration::from_millis(1);
        h.press_left_at(t3, n);
        assert_eq!(h.term.selection_text(), None);
        h.release(MouseButton::Left, n);

        let mut blank = Harness::new(4, 1);
        blank.feed(b"    ");
        let b = Instant::now();
        blank.move_px(f64::from(ORIGIN.0) + 5.0, y, n);
        click(&mut blank, b, n);
        blank.press_left_at(b + Duration::from_millis(50), n);
        assert!(
            blank
                .term
                .selection_text()
                .is_none_or(|text| text.is_empty())
        );
        assert_eq!(blank.release(MouseButton::Left, n), Action::None);
    }

    #[test]
    fn double_click_relaxes_same_cell_not_adjacent_row_or_far() {
        let mut h = Harness::new(10, 2);
        h.feed(b"word word\r\nnext line");
        let n = ModifiersState::empty();
        let t0 = Instant::now();
        let x = f64::from(ORIGIN.0) + 5.0;
        let top = f64::from(ORIGIN.1);
        h.move_px(x, top + 1.0, n);
        click(&mut h, t0, n);
        let t1 = t0 + Duration::from_millis(100);
        h.move_px(x, top + 19.0, n);
        h.press_left_at(t1, n);
        assert_eq!(h.term.selection_text().as_deref(), Some("word"));
        h.release(MouseButton::Left, n);

        let t2 = t1 + Duration::from_secs(1);
        h.move_px(x, top + 19.0, n);
        click(&mut h, t2, n);
        let t3 = t2 + Duration::from_millis(100);
        h.move_px(x, top + 21.0, n);
        h.press_left_at(t3, n);
        assert_eq!(h.term.selection_text(), None);
        h.release(MouseButton::Left, n);

        let t4 = t3 + Duration::from_secs(1);
        h.move_px(x, top + 10.0, n);
        click(&mut h, t4, n);
        let t5 = t4 + Duration::from_millis(100);
        h.move_px(x + 50.0, top + 10.0, n);
        h.press_left_at(t5, n);
        assert_eq!(h.term.selection_text(), None);
        h.release(MouseButton::Left, n);
    }

    #[test]
    fn double_click_drag_expands_by_word_in_both_directions() {
        let mut h = Harness::new(17, 1);
        h.feed(b"alpha beta gamma");
        let n = ModifiersState::empty();
        let t0 = Instant::now();
        let y = f64::from(ORIGIN.1) + 10.0;
        let x = |col: usize| f64::from(ORIGIN.0) + (col as f64 + 0.5) * 10.0;
        h.move_px(x(7), y, n);
        click(&mut h, t0, n);
        h.press_left_at(t0 + Duration::from_millis(100), n);
        assert_eq!(h.term.selection_text().as_deref(), Some("beta"));
        assert_eq!(h.move_px(x(1), y, n), Action::Redraw);
        assert_eq!(h.term.selection_text().as_deref(), Some("alpha beta"));
        assert_eq!(h.move_px(x(12), y, n), Action::Redraw);
        assert_eq!(h.term.selection_text().as_deref(), Some("beta gamma"));
        assert_eq!(h.move_px(x(7), y, n), Action::Redraw);
        assert_eq!(h.term.selection_text().as_deref(), Some("beta"));
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::CopyPrimary("beta".into())
        );
    }

    #[test]
    fn double_click_cancelled_by_events_reporting_and_shift_route() {
        let mut h = Harness::new(16, 1);
        h.feed(b"word word word");
        let n = ModifiersState::empty();
        let s = ModifiersState::SHIFT;
        let y = f64::from(ORIGIN.1) + 10.0;
        let x = f64::from(ORIGIN.0) + 5.0;
        let mut t = Instant::now();
        let first = |h: &mut Harness, t: Instant| {
            h.move_px(x, y, n);
            click(h, t, n);
        };
        let no_double = |h: &mut Harness, t: Instant| {
            h.press_left_at(t, n);
            assert_eq!(h.term.selection_text(), None);
            h.release(MouseButton::Left, n);
        };
        for event in [
            WindowEvent::Focused(false),
            WindowEvent::CursorLeft {
                device_id: DeviceId::dummy(),
            },
            wheel_event(0.25),
        ] {
            t += Duration::from_secs(1);
            first(&mut h, t);
            h.act(&event, n);
            no_double(&mut h, t + Duration::from_millis(100));
        }
        t += Duration::from_secs(1);
        first(&mut h, t);
        h.mouse.cancel_drag();
        no_double(&mut h, t + Duration::from_millis(100));
        t += Duration::from_secs(1);
        first(&mut h, t);
        h.press(MouseButton::Right, n);
        h.release(MouseButton::Right, n);
        no_double(&mut h, t + Duration::from_millis(100));
        t += Duration::from_secs(1);
        h.move_px(x, y, n);
        h.press_left_at(t, n);
        h.move_px(f64::from(ORIGIN.0) + 15.0, y, n);
        h.move_px(x, y, n);
        h.release(MouseButton::Left, n);
        no_double(&mut h, t + Duration::from_millis(100));

        let mut tui = Harness::new(9, 1);
        tui.feed(b"abc def x\x1b[?1002h\x1b[?1006h");
        let u = Instant::now();
        let tx = f64::from(ORIGIN.0) + 45.0;
        tui.move_px(tx, y, n);
        for dt in [0, 100] {
            assert_eq!(
                tui.press_left_at(u + Duration::from_millis(dt), n),
                Action::Write(b"\x1b[<0;5;1M".to_vec())
            );
            tui.release(MouseButton::Left, n);
        }
        assert_eq!(tui.term.selection_text(), None);
        let v = u + Duration::from_secs(1);
        tui.move_px(tx, y, s);
        click(&mut tui, v, s);
        assert_eq!(
            tui.press_left_at(v + Duration::from_millis(100), s),
            Action::Redraw
        );
        assert_eq!(tui.term.selection_text().as_deref(), Some("def"));
        assert_eq!(
            tui.release(MouseButton::Left, s),
            Action::CopyPrimary("def".into())
        );
    }

    #[test]
    fn double_click_on_edges_needs_real_drag_for_autoscroll() {
        let mut h = Harness::new(5, 2);
        h.feed(b"abcde\r\nfghij\r\nklmno\r\npqrst");
        let n = ModifiersState::empty();
        let t0 = Instant::now();
        let x = f64::from(ORIGIN.0) + 25.0;
        let top = f64::from(ORIGIN.1);
        h.move_px(x, top + 5.0, n);
        click(&mut h, t0, n);
        let t1 = t0 + Duration::from_millis(100);
        h.press_left_at(t1, n);
        assert_eq!(h.term.selection_text().as_deref(), Some("klmno"));
        assert_eq!(h.tick(t1 + Duration::from_millis(20)), (false, None));
        assert_eq!(h.term.view(), 0);
        let t2 = t1 + Duration::from_millis(30);
        assert_eq!(h.move_px(x, 0.0, n), Action::None);
        let due = h.tick(t2).1.expect("edge deadline");
        assert_eq!(due.duration_since(t2), Duration::from_millis(120));
        assert!(h.tick(due).0);
        assert_eq!(h.term.view(), 1);
        h.release(MouseButton::Left, n);

        let mut bottom = Harness::new(5, 2);
        bottom.feed(b"abcde\r\nfghij\r\nklmno\r\npqrst");
        let b = Instant::now();
        bottom.move_px(x, top + 35.0, n);
        click(&mut bottom, b, n);
        bottom.press_left_at(b + Duration::from_millis(100), n);
        assert_eq!(bottom.term.selection_text().as_deref(), Some("pqrst"));
        assert_eq!(bottom.tick(b + Duration::from_millis(120)), (false, None));
        assert_eq!(bottom.term.view(), 0);
    }

    #[test]
    fn drag_survives_output_erase_redraw_and_copies_latest() {
        let mut h = Harness::new(8, 3);
        h.feed(b"abcdef\r\nghijkl\r\nmnopqr");
        let n = ModifiersState::empty();
        h.move_to(1, 0, n);
        h.press(MouseButton::Left, n);
        assert_eq!(h.move_to(3, 1, n), Action::Redraw);
        assert_eq!(h.term.selection_text().as_deref(), Some("bcdef\nghij"));
        h.feed(b"\x1b[3;1HZZ");
        assert_eq!(h.term.selection_text().as_deref(), Some("bcdef\nghij"));
        h.feed(b"\x1b[1;2HXY");
        assert_eq!(h.term.selection_text().as_deref(), Some("XYdef\nghij"));
        h.feed(b"\x1b[2J\x1b[Hfinal\r\nsecond\r\nthird");
        assert_eq!(h.term.selection_text().as_deref(), Some("inal\nseco"));
        assert_eq!(h.move_to(4, 1, n), Action::Redraw);
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::CopyPrimary("inal\nsecon".into())
        );
    }

    #[test]
    fn shift_drag_copies_release_text_after_tui_redraw_until_next_press() {
        let mut h = Harness::new(12, 2);
        h.feed(b"\x1b[?1049h\x1b[?1002h\x1b[?1006h\x1b[?5522h\x1b[>3ubefore");
        assert!(h.term.forwards_copy_shortcut());
        let n = ModifiersState::empty();
        let s = ModifiersState::SHIFT;
        h.move_to(0, 0, s);
        assert_eq!(h.press(MouseButton::Left, s), Action::Redraw);
        assert_eq!(h.move_to(5, 0, n), Action::Redraw);
        assert_eq!(h.term.copy_selection_text().as_deref(), Some("before"));
        assert!(!h.term.forwards_copy_shortcut());
        h.feed(b"\x1b[Hchosen");
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::CopyPrimary("chosen".into())
        );

        h.feed(b"\x1b[2J\x1b[Hlatest");
        assert_eq!(h.term.selection_text(), None);
        assert_eq!(h.term.copy_selection_text().as_deref(), Some("chosen"));
        assert!(!h.term.forwards_copy_shortcut());
        h.feed(b"\x1b[Hsecond");
        assert_eq!(h.term.copy_selection_text().as_deref(), Some("chosen"));
        assert_eq!(
            h.press(MouseButton::Left, n),
            Action::Write(b"\x1b[<0;6;1M".to_vec())
        );
        assert_eq!(h.term.copy_selection_text(), None);
        assert!(h.term.forwards_copy_shortcut());
    }

    #[test]
    fn double_click_held_survives_refresh_scroll_and_copies() {
        let mut h = Harness::new(12, 2);
        h.feed(b"alpha beta\r\ngamma delta");
        let n = ModifiersState::empty();
        let t0 = Instant::now();
        h.move_to(1, 0, n);
        click(&mut h, t0, n);
        h.press_left_at(t0 + Duration::from_millis(100), n);
        assert_eq!(h.term.selection_text().as_deref(), Some("alpha"));
        h.feed(b"\x1b[1;1Homega");
        assert_eq!(h.term.selection_text().as_deref(), Some("omega"));
        h.feed(b"\x1b[2;1H\r\nnext");
        assert_eq!(h.term.selection_text().as_deref(), Some("omega"));
        assert_eq!(
            h.release(MouseButton::Left, n),
            Action::CopyPrimary("omega".into())
        );
        h.feed(b"\x1b[1;1HZ");
        assert_eq!(h.term.selection_text(), None);
        assert_eq!(h.term.copy_selection_text().as_deref(), Some("omega"));
        h.term.clear_selection();
        assert_eq!(h.term.copy_selection_text(), None);
    }

    #[test]
    fn focus_and_cursor_leave_clear_dragging_then_output_cancels() {
        let n = ModifiersState::empty();
        let mut h = Harness::new(8, 2);
        h.feed(b"abcdef\r\nghijkl");
        h.move_to(1, 0, n);
        h.press(MouseButton::Left, n);
        assert_eq!(h.move_to(2, 0, n), Action::Redraw);
        assert_eq!(h.term.selection_text().as_deref(), Some("bc"));
        h.act(&WindowEvent::Focused(false), n);
        h.feed(b"\x1b[1;1HX");
        assert_eq!(h.term.selection_text(), None);
        assert_eq!(h.release(MouseButton::Left, n), Action::None);
        assert_eq!(h.move_to(3, 0, n), Action::None);
        assert_eq!(h.term.selection_text(), None);

        let mut left = Harness::new(8, 2);
        left.feed(b"abcdef\r\nghijkl");
        left.move_to(1, 0, n);
        left.press(MouseButton::Left, n);
        assert_eq!(left.move_to(2, 0, n), Action::Redraw);
        assert_eq!(left.term.selection_text().as_deref(), Some("bc"));
        left.cursor_left(n);
        left.feed(b"\x1b[1;1HX");
        assert_eq!(left.term.selection_text(), None);
        assert_eq!(left.release(MouseButton::Left, n), Action::None);
    }

    #[test]
    fn explicit_clear_does_not_revive_invalidated_selection() {
        let n = ModifiersState::empty();
        let mut h = Harness::new(8, 2);
        h.feed(b"abcdef\r\nghijkl");
        h.move_to(1, 0, n);
        h.press(MouseButton::Left, n);
        assert_eq!(h.move_to(2, 0, n), Action::Redraw);
        assert_eq!(h.term.selection_text().as_deref(), Some("bc"));
        h.term.clear_selection();
        assert_eq!(h.tick(Instant::now()), (false, None));
        assert_eq!(h.move_to(3, 0, n), Action::None);
        assert_eq!(h.term.selection_text(), None);
        assert_eq!(h.release(MouseButton::Left, n), Action::None);

        let mut alt = Harness::new(8, 2);
        alt.feed(b"abcdef\r\nghijkl");
        alt.move_to(1, 0, n);
        alt.press(MouseButton::Left, n);
        assert_eq!(alt.move_to(2, 0, n), Action::Redraw);
        alt.feed(b"\x1b[?1049h");
        assert_eq!(alt.tick(Instant::now()), (false, None));
        assert_eq!(alt.move_to(3, 0, n), Action::None);
        assert_eq!(alt.term.selection_text(), None);
        alt.feed(b"\x1b[?1049l");
        assert_eq!(alt.term.selection_text(), None);
        assert_eq!(alt.release(MouseButton::Left, n), Action::None);
    }

    fn click(h: &mut Harness, now: Instant, mods: ModifiersState) {
        let _ = h.press_left_at(now, mods);
        let _ = h.release(MouseButton::Left, mods);
    }
}
