//! Kitty graphics frame compositing and bounded animation playback.

use std::time::{Duration, Instant};

use super::Error;
use super::command::Command;
use super::pixels::{self, Raster};

const MAX_FRAMES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Stopped,
    Loading,
    Running,
}

#[derive(Clone, Copy)]
struct Blit {
    dx: u32,
    dy: u32,
    sx: u32,
    sy: u32,
    width: u32,
    height: u32,
    replace: bool,
}

#[derive(Clone)]
pub(super) struct Frame {
    pub(super) raster: Raster,
    pub(super) delay: u32,
}

pub(super) struct Animation {
    pub(super) frames: Vec<Frame>,
    current: usize,
    mode: Mode,
    loops: u32,
    completed: u32,
    deadline: Option<Instant>,
}

impl Animation {
    pub(super) fn new(raster: Raster) -> Self {
        Self {
            frames: vec![Frame { raster, delay: 0 }],
            current: 0,
            mode: Mode::Stopped,
            loops: 0,
            completed: 0,
            deadline: None,
        }
    }

    pub(super) fn raster(&self) -> &Raster {
        &self.frames[self.current].raster
    }

    pub(super) fn raster_mut(&mut self) -> &mut Raster {
        let current = self.current;
        &mut self.frames[current].raster
    }

    pub(super) fn current_frame(&self) -> usize {
        self.current
    }

    pub(super) fn bytes(&self) -> usize {
        self.frames.len().saturating_mul(self.raster().bytes())
    }

    fn frame_at(&self, number: u32) -> Result<&Frame, Error> {
        if number == 0 || number as usize > self.frames.len() {
            return Err(Error::NoImage);
        }
        Ok(&self.frames[number as usize - 1])
    }

    fn frame_at_mut(&mut self, number: u32) -> Result<&mut Frame, Error> {
        if number == 0 || number as usize > self.frames.len() {
            return Err(Error::NoImage);
        }
        Ok(&mut self.frames[number as usize - 1])
    }

    fn over(source: u32, dest: u32) -> u32 {
        let inverse = 255 - (source >> 24);
        if inverse == 0 {
            return source;
        }
        if inverse == 255 {
            return dest;
        }
        let mut result = source;
        for shift in [0u32, 8, 16, 24] {
            let channel = (dest >> shift) & 255;
            result += ((channel * inverse + 127) / 255) << shift;
        }
        result
    }

    fn validate_rect(
        dst_width: u32,
        dst_height: u32,
        src_width: u32,
        src_height: u32,
        blit: Blit,
    ) -> Result<(), Error> {
        let Blit {
            dx,
            dy,
            sx,
            sy,
            width,
            height,
            ..
        } = blit;
        if width == 0
            || height == 0
            || sx > src_width
            || sy > src_height
            || dx > dst_width
            || dy > dst_height
            || width > src_width - sx
            || height > src_height - sy
            || width > dst_width - dx
            || height > dst_height - dy
        {
            return Err(Error::Malformed);
        }
        Ok(())
    }

    fn blit(dst: &mut Raster, src: &Raster, blit: Blit) -> Result<(), Error> {
        Self::validate_rect(dst.width, dst.height, src.width, src.height, blit)?;
        let Blit {
            dx,
            dy,
            sx,
            sy,
            width,
            height,
            replace,
        } = blit;
        if std::ptr::eq(dst.pixels.as_ptr(), src.pixels.as_ptr())
            && dx < sx + width
            && sx < dx + width
            && dy < sy + height
            && sy < dy + height
        {
            return Err(Error::Malformed);
        }
        let dst_width = dst.width as usize;
        let src_width = src.width as usize;
        let width = width as usize;
        let height = height as usize;
        for line in 0..height {
            let from = (line + sy as usize) * src_width + sx as usize;
            let to = (line + dy as usize) * dst_width + dx as usize;
            if replace {
                dst.pixels[to..to + width].copy_from_slice(&src.pixels[from..from + width]);
            } else {
                for column in 0..width {
                    let source = src.pixels[from + column];
                    let dest = &mut dst.pixels[to + column];
                    *dest = Self::over(source, *dest);
                }
            }
        }
        Ok(())
    }

    fn blit_self(frame: &mut Raster, blit: Blit) -> Result<(), Error> {
        Self::validate_rect(frame.width, frame.height, frame.width, frame.height, blit)?;
        let Blit {
            dx,
            dy,
            sx,
            sy,
            width,
            height,
            replace,
        } = blit;
        if dx < sx + width && sx < dx + width && dy < sy + height && sy < dy + height {
            return Err(Error::Malformed);
        }
        let row_width = frame.width as usize;
        let width = width as usize;
        let height = height as usize;
        let pixels = &mut frame.pixels;
        for line in 0..height {
            let from = (line + sy as usize) * row_width + sx as usize;
            let to = (line + dy as usize) * row_width + dx as usize;
            if replace {
                pixels.copy_within(from..from + width, to);
            } else {
                for column in 0..width {
                    let source = pixels[from + column];
                    let dest = &mut pixels[to + column];
                    *dest = Self::over(source, *dest);
                }
            }
        }
        Ok(())
    }

    pub(super) fn add(&mut self, command: &Command, patch: &Raster) -> Result<(), Error> {
        let (root_width, root_height, root_len, root_indexed) = {
            let root = &self.frames.first().ok_or(Error::NoImage)?.raster;
            (
                root.width,
                root.height,
                root.pixels.len(),
                root.indices.is_some(),
            )
        };
        if patch.indices.is_some() || root_indexed {
            return Err(Error::Unsupported);
        }
        if command.x_offset > 1 {
            return Err(Error::Malformed);
        }
        let blit = Blit {
            dx: command.x,
            dy: command.y,
            sx: 0,
            sy: 0,
            width: patch.width,
            height: patch.height,
            replace: command.x_offset == 1,
        };
        if command.r != 0 {
            let frame = self.frame_at_mut(command.r)?;
            Self::blit(&mut frame.raster, patch, blit)?;
            if command.z != 0 {
                frame.delay = u32::try_from(command.z.max(0)).unwrap_or(u32::MAX);
            }
            return Ok(());
        }
        if self.frames.len() >= MAX_FRAMES {
            return Err(Error::NoSpace);
        }
        let base = if command.c == 0 {
            None
        } else {
            Some(self.frame_at(command.c)?.raster.pixels.clone())
        };
        let pixels = match base {
            Some(pixels) => pixels,
            None => {
                let color = pixels::premultiply(
                    (command.y_offset >> 24) as u8,
                    (command.y_offset >> 16) as u8,
                    (command.y_offset >> 8) as u8,
                    command.y_offset as u8,
                );
                vec![color; root_len]
            }
        };
        let mut canvas = Raster {
            width: root_width,
            height: root_height,
            pixels,
            indices: None,
        };
        Self::blit(&mut canvas, patch, blit)?;
        let delay = if command.z == 0 {
            40
        } else {
            u32::try_from(command.z.max(0)).unwrap_or(u32::MAX)
        };
        self.frames.push(Frame {
            raster: canvas,
            delay,
        });
        Ok(())
    }

    pub(super) fn compose(&mut self, command: &Command) -> Result<(), Error> {
        self.frame_at(command.r)?;
        self.frame_at(command.c)?;
        if self.frames[command.r as usize - 1].raster.indices.is_some() {
            return Err(Error::Unsupported);
        }
        if command.c_flag > 1 {
            return Err(Error::Malformed);
        }
        let (src_width, src_height) = {
            let source = &self.frames[command.r as usize - 1].raster;
            (source.width, source.height)
        };
        let width = if command.w != 0 { command.w } else { src_width };
        let height = if command.h != 0 {
            command.h
        } else {
            src_height
        };
        let blit = Blit {
            dx: command.x,
            dy: command.y,
            sx: command.x_offset,
            sy: command.y_offset,
            width,
            height,
            replace: command.c_flag == 1,
        };
        if command.r == command.c {
            let frame = &mut self.frames[command.r as usize - 1].raster;
            return Self::blit_self(frame, blit);
        }
        let source_index = command.r as usize - 1;
        let dest_index = command.c as usize - 1;
        if source_index < dest_index {
            let (left, right) = self.frames.split_at_mut(dest_index);
            let source = &left[source_index].raster;
            let dest = &mut right[0].raster;
            Self::blit(dest, source, blit)
        } else {
            let (left, right) = self.frames.split_at_mut(source_index);
            let dest = &mut left[dest_index].raster;
            let source = &right[0].raster;
            Self::blit(dest, source, blit)
        }
    }

    pub(super) fn control(&mut self, command: &Command) -> Result<(), Error> {
        if self.raster().indices.is_some() {
            return Err(Error::Unsupported);
        }
        if command.s > 3 {
            return Err(Error::Malformed);
        }
        if command.c as usize > self.frames.len() || command.r as usize > self.frames.len() {
            return Err(Error::NoImage);
        }
        if command.r != 0 && command.z != 0 {
            self.frames[command.r as usize - 1].delay =
                u32::try_from(command.z.max(0)).unwrap_or(u32::MAX);
        }
        if command.c != 0 {
            self.current = command.c as usize - 1;
        }
        if command.v != 0 {
            self.loops = command.v - 1;
        }
        self.mode = match command.s {
            1 => Mode::Stopped,
            2 => Mode::Loading,
            3 => Mode::Running,
            _ => self.mode,
        };
        if self.mode == Mode::Stopped {
            self.completed = 0;
        }
        self.deadline = None;
        Ok(())
    }

    pub(super) fn remove(&mut self, number: u32) -> Result<(), Error> {
        self.frame_at(number)?;
        if self.frames.len() <= 1 {
            return Err(Error::Malformed);
        }
        let index = number as usize - 1;
        self.frames.remove(index);
        if self.current > index || self.current >= self.frames.len() {
            self.current = self.current.saturating_sub(1);
        }
        self.deadline = None;
        Ok(())
    }

    /// Return the next wake-up instant. Loading animations sleep indefinitely
    /// at the last frame, and a cycle of zero-delay frames must never busy-loop.
    pub(super) fn tick(&mut self, now: Instant) -> Option<Instant> {
        if self.mode == Mode::Stopped || self.frames.len() <= 1 {
            return None;
        }
        let mut deadline = match self.deadline {
            Some(deadline) => deadline,
            None => now.checked_add(Duration::from_millis(u64::from(
                self.frames[self.current].delay,
            )))?,
        };
        for _ in 0..self.frames.len() {
            if now < deadline {
                self.deadline = Some(deadline);
                return Some(deadline);
            }
            if self.current + 1 == self.frames.len() {
                if self.mode == Mode::Loading {
                    self.deadline = Some(deadline);
                    return None;
                }
                self.completed = self.completed.saturating_add(1);
                if self.loops != 0 && self.completed >= self.loops {
                    self.mode = Mode::Stopped;
                    self.completed = 0;
                    self.deadline = None;
                    return None;
                }
                self.current = 0;
            } else {
                self.current += 1;
            }
            let Some(next) = deadline.checked_add(Duration::from_millis(u64::from(
                self.frames[self.current].delay,
            ))) else {
                self.deadline = None;
                return None;
            };
            deadline = next;
        }
        let delay = deadline.saturating_duration_since(now);
        if !delay.is_zero() {
            self.deadline = Some(deadline);
            return Some(deadline);
        }
        self.deadline = None;
        if self.frames.iter().any(|frame| frame.delay != 0) {
            return now.checked_add(Duration::from_millis(1));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command() -> Command {
        Command::default()
    }

    #[test]
    fn partial_animation_updates_source_over_bounded_playback_and_frame_deletion() {
        let mut animation = Animation::new(Raster {
            width: 2,
            height: 1,
            pixels: vec![0xff00_00ff, 0xff00_ff00],
            indices: None,
        });
        let patch = Raster {
            width: 1,
            height: 1,
            pixels: vec![0x8080_0000],
            indices: None,
        };
        let mut edit = command();
        edit.c = 1;
        edit.z = 20;
        animation.add(&edit, &patch).unwrap();
        let mut control = command();
        control.s = 3;
        control.v = 2;
        control.r = 1;
        control.z = 10;
        animation.control(&control).unwrap();
        let start = Instant::now();
        assert_eq!(
            animation.tick(start),
            Some(start + Duration::from_millis(10))
        );
        let second = start + Duration::from_millis(10);
        assert_eq!(
            animation.tick(second),
            Some(start + Duration::from_millis(30))
        );
        assert_eq!(animation.raster().pixels, vec![0xff80_007f, 0xff00_ff00]);
        assert_eq!(animation.tick(start + Duration::from_millis(30)), None);
        let mut compose = command();
        compose.r = 1;
        compose.c = 1;
        assert_eq!(animation.compose(&compose), Err(Error::Malformed));
        let mut compose = command();
        compose.r = 2;
        compose.c = 1;
        compose.x = 1;
        compose.w = 1;
        compose.c_flag = 1;
        animation.compose(&compose).unwrap();
        animation.remove(2).unwrap();
        assert_eq!(animation.raster().pixels, vec![0xff00_00ff, 0xff80_007f]);
    }

    #[test]
    fn loading_stops_at_the_last_frame_and_zero_delay_cycles_do_not_busy_loop() {
        let mut animation = Animation::new(Raster {
            width: 1,
            height: 1,
            pixels: vec![0xff00_0000],
            indices: None,
        });
        let patch = Raster {
            width: 1,
            height: 1,
            pixels: vec![0xff00_00ff],
            indices: None,
        };
        let mut add = command();
        add.z = 0;
        animation.add(&add, &patch).unwrap();
        let mut control = command();
        control.s = 2;
        control.c = 2;
        let start = Instant::now();
        animation.control(&control).unwrap();
        assert_eq!(
            animation.tick(start),
            Some(start + Duration::from_millis(40))
        );
        assert_eq!(animation.tick(start + Duration::from_millis(40)), None);
        assert_eq!(animation.tick(start + Duration::from_millis(100)), None);

        let mut zero = Animation::new(Raster {
            width: 1,
            height: 1,
            pixels: vec![0xff00_0000],
            indices: None,
        });
        let mut add = command();
        add.z = -1;
        zero.add(&add, &patch).unwrap();
        let mut control = command();
        control.s = 3;
        zero.control(&control).unwrap();
        assert_eq!(zero.tick(start), None);
    }
}
