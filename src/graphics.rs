//! Kitty graphics store, one per terminal screen. The only data retained
//! between APCs of a transfer is the first command and decoded payload.

mod animation;
mod command;
mod pixels;
mod placeholder;
mod placement;

use std::cell::RefCell;
use std::collections::HashMap;
use std::error::Error as StdError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use pangocairo::cairo::{Antialias, Context, ImageSurface};

use crate::grid::Grid;
use crate::model::{Color, Colors, Row, WindowSize};
use crate::terminal::Terminal;
use animation::Animation;
use command::Command;
pub use placement::Layer;
use placement::{CellSize, Placement, Point};

const ANONYMOUS: u64 = 1 << 32;
const MAX_IMAGES: usize = 4096;
const MAX_PLACEMENTS: usize = 8192;
const QUOTA: usize = 320 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;
const SURFACE_CACHE_BYTES: usize = 24 * 1024 * 1024;
const SURFACE_CACHE_ENTRIES: usize = 16;
static NEXT_GRAPHICS_REVISION: AtomicU64 = AtomicU64::new(1);

fn next_revision() -> u64 {
    NEXT_GRAPHICS_REVISION.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Error {
    Unsupported,
    TooLarge,
    NoSpace,
    NoImage,
    NoParent,
    Cycle,
    TooDeep,
    Malformed,
    Image(&'static str),
}

impl Error {
    fn message(self, _command: &Command) -> &'static str {
        match self {
            Error::Unsupported => "EINVAL:Unsupported image encoding",
            Error::TooLarge => "EFBIG:Image too large",
            Error::NoSpace => "ENOSPC:Image storage quota exceeded",
            Error::NoImage => "ENOENT:Image or frame not found",
            Error::NoParent => "ENOPARENT:Parent placement not found",
            Error::Cycle => "ECYCLE:Placement cycle",
            Error::TooDeep => "ETOODEEP:Placement chain too deep",
            Error::Malformed => "EINVAL:Invalid graphics command or data",
            Error::Image(message) => message,
        }
    }
}

struct Image {
    number: u32,
    sequence: u64,
    animation: Animation,
    refs: usize,
    transient: bool,
}

struct CachedSurface {
    surface: ImageSurface,
    bytes: usize,
    last_used: u64,
}

struct SurfaceCache {
    entries: HashMap<u64, CachedSurface>,
    bytes: usize,
    clock: u64,
    budget: usize,
    max_entries: usize,
}

impl Default for SurfaceCache {
    fn default() -> Self {
        Self::new(SURFACE_CACHE_BYTES, SURFACE_CACHE_ENTRIES)
    }
}

fn surface_bytes(surface: &ImageSurface) -> usize {
    let stride = usize::try_from(surface.stride()).unwrap_or(0);
    let height = usize::try_from(surface.height()).unwrap_or(0);
    stride.saturating_mul(height)
}

impl SurfaceCache {
    fn new(budget: usize, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            clock: 0,
            budget,
            max_entries,
        }
    }

    fn fits(&self, bytes: usize) -> bool {
        bytes <= self.budget && self.max_entries != 0
    }

    fn get(&mut self, key: u64) -> Option<&ImageSurface> {
        self.clock = self.clock.wrapping_add(1);
        let entry = self.entries.get_mut(&key)?;
        entry.last_used = self.clock;
        Some(&entry.surface)
    }

    fn insert(&mut self, key: u64, surface: ImageSurface) -> Option<&ImageSurface> {
        self.remove(key);
        let bytes = surface_bytes(&surface);
        if !self.fits(bytes) {
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
                || self.bytes.saturating_add(bytes) > self.budget)
        {
            self.evict_one();
        }
        self.entries.insert(
            key,
            CachedSurface {
                surface,
                bytes,
                last_used: self.clock,
            },
        );
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.get(&key).map(|entry| &entry.surface)
    }

    fn remove(&mut self, key: u64) {
        if let Some(entry) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(entry.bytes);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    fn evict_one(&mut self) {
        let Some(key) = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(&key, _)| key)
        else {
            return;
        };
        self.remove(key);
    }
}

#[derive(Default)]
pub struct Graphics {
    images: HashMap<u64, Image>,
    placements: Vec<Placement>,
    pending: Option<Command>,
    transfer: Vec<u8>,
    used: usize,
    sequence: u64,
    next_id: u32,
    surface_cache: RefCell<SurfaceCache>,
    revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    x: usize,
    y: usize,
    column: u32,
    row: u32,
    count: usize,
}

#[derive(Default)]
struct VirtualLayout {
    spans: HashMap<usize, Vec<Span>>,
    anchors: HashMap<u64, Point>,
}

fn marks(extra: &str) -> [u32; 3] {
    let mut result = [0u32; 3];
    for (slot, ch) in extra.chars().take(3).enumerate() {
        result[slot] = ch as u32;
    }
    result
}

fn color_id(color: Color) -> u32 {
    match color {
        Color::Foreground | Color::Background | Color::Cursor => 0,
        Color::Indexed(index) => u32::from(index),
        Color::Rgb(red, green, blue) => {
            (u32::from(red) << 16) | (u32::from(green) << 8) | u32::from(blue)
        }
    }
}

fn position_in(
    placements: &[Placement],
    placement: &Placement,
    anchors: &HashMap<u64, Point>,
) -> Option<Point> {
    let mut position = placement.position?;
    let mut ancestor = placement.parent;
    let mut depth = 0usize;
    while let Some(uid) = ancestor {
        depth += 1;
        if depth > placements.len() {
            return None;
        }
        let (parent_position, parent_ancestor) = {
            let parent = placements.iter().find(|item| item.uid == uid)?;
            (parent.position, parent.parent)
        };
        let anchor = anchors.get(&uid).copied().or(parent_position)?;
        position.x = position.x.saturating_add(anchor.x);
        position.y = position.y.saturating_add(anchor.y);
        ancestor = parent_ancestor;
    }
    Some(position)
}

fn build_spans<'a>(
    placements: &[Placement],
    view: usize,
    cols: usize,
    rows: usize,
    row_at: impl Fn(usize) -> Option<&'a Row>,
) -> VirtualLayout {
    let mut templates: HashMap<u64, usize> = HashMap::new();
    // Walk backwards so a wildcard placement id selects the first matching
    // template in paint order. Anonymous image ids cannot appear in a cell.
    for (index, placement) in placements.iter().enumerate().rev() {
        if !placement.virtual_ {
            continue;
        }
        if placement.image >= ANONYMOUS {
            continue;
        }
        templates.insert(placement.image << 32, index);
        if placement.id != 0 {
            templates.insert((placement.image << 32) | u64::from(placement.id), index);
        }
    }
    let mut layout = VirtualLayout {
        spans: HashMap::new(),
        anchors: HashMap::new(),
    };
    if templates.is_empty() {
        return layout;
    }
    let view = i64::try_from(view).unwrap_or(i64::MAX);
    for y in 0..rows {
        let Some(row) = row_at(y) else {
            continue;
        };
        let live = i64::try_from(y).unwrap_or(i64::MAX).saturating_sub(view);
        let mut previous = None;
        for (x, cell) in row.cells.iter().enumerate() {
            if x >= cols {
                break;
            }
            if cell.ch != placeholder::CHARACTER {
                previous = None;
                continue;
            }
            let extra: &str = &cell.extra;
            let tile = placeholder::Tile::decode(
                color_id(cell.style.fg),
                color_id(cell.style.underline_color),
                marks(extra),
                previous,
            );
            previous = Some(tile);
            let key = (u64::from(tile.id) << 32) | u64::from(tile.placement);
            let Some(&index) = templates.get(&key) else {
                continue;
            };
            let column = i64::try_from(x).unwrap_or(i64::MAX);
            let anchor = layout
                .anchors
                .entry(placements[index].uid)
                .or_insert(Point { x: column, y: live });
            anchor.x = anchor.x.min(column);
            anchor.y = anchor.y.min(live);
            let spans = layout.spans.entry(index).or_default();
            if let Some(span) = spans.last_mut()
                && span.y == y
                && span.x.saturating_add(span.count) == x
                && span.row == tile.row
                && span
                    .column
                    .saturating_add(u32::try_from(span.count).unwrap_or(u32::MAX))
                    == tile.column
            {
                span.count = span.count.saturating_add(1);
                continue;
            }
            spans.push(Span {
                x,
                y,
                column: tile.column,
                row: tile.row,
                count: 1,
            });
        }
    }
    layout
}

fn decoded_bound(length: usize, padded: bool) -> Option<usize> {
    if padded {
        if !length.is_multiple_of(4) {
            return None;
        }
        Some(length / 4 * 3)
    } else {
        match length % 4 {
            0 => Some(length / 4 * 3),
            1 => None,
            2 => Some(length / 4 * 3 + 1),
            3 => Some(length / 4 * 3 + 2),
            _ => None,
        }
    }
}

impl Graphics {
    pub fn cancel(&mut self) {
        self.pending = None;
        if self.transfer.capacity() > 65536 {
            self.transfer = Vec::new();
        } else {
            self.transfer.clear();
        }
    }

    pub fn has_absolute(&self) -> bool {
        self.placements
            .iter()
            .any(|placement| !placement.virtual_ && placement.parent.is_none())
    }

    pub fn is_empty(&self) -> bool {
        self.placements.is_empty()
    }

    /// Revision of this graphics state. Empty graphics start at zero; every
    /// externally visible mutation (execute, scroll, recolor, clear_visible,
    /// or a dirty tick) takes a fresh globally unique value.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Virtual placements, and relative children anchored to their placeholder
    /// layout, cannot be reused for partial row repainting. A virtual placement
    /// in the list covers all children attached to it.
    pub fn has_placeholder_dependency(&self) -> bool {
        self.placements.iter().any(|placement| placement.virtual_)
    }

    /// Cairo/Pixman resampling can differ under partial clips. Only fall back
    /// to a full frame when a dirty row actually crosses a scaled image.
    pub fn scaled_intersects(&self, size: WindowSize, view: usize, dirty: &[usize]) -> bool {
        let cell = CellSize::from_window(size);
        let anchors = HashMap::new();
        self.placements.iter().any(|placement| {
            let geometry = placement.geometry(cell);
            if geometry.width == f64::from(placement.source.width)
                && geometry.height == f64::from(placement.source.height)
            {
                return false;
            }
            let Some(pos) = position_in(&self.placements, placement, &anchors) else {
                return false;
            };
            if pos.x >= i64::from(size.num_cols)
                || pos.x.saturating_add(i64::from(geometry.cols)) <= 0
            {
                return false;
            }
            let y = pos
                .y
                .saturating_add(i64::try_from(view).unwrap_or(i64::MAX));
            let start = y.saturating_add(i64::from(placement.clip_top));
            let end = y.saturating_add(i64::from(
                geometry.rows.saturating_sub(placement.clip_bottom),
            ));
            let index = dirty.partition_point(|&row| (row as i64) < start);
            dirty.get(index).is_some_and(|&row| (row as i64) < end)
        })
    }

    fn bump_revision(&mut self) {
        self.revision = next_revision();
    }

    pub fn recolor(&mut self, colors: &Colors) {
        for image in self.images.values_mut() {
            image.animation.raster_mut().recolor(colors);
        }
        self.clear_surfaces();
        self.bump_revision();
    }

    fn invalidate_surface(&mut self, key: u64) {
        self.surface_cache.get_mut().remove(key);
    }

    fn clear_surfaces(&mut self) {
        self.surface_cache.get_mut().clear();
    }

    fn sequence_id(&mut self) -> u64 {
        self.sequence = self.sequence.wrapping_add(1);
        self.sequence
    }

    fn assign_id(&mut self) -> u32 {
        loop {
            self.next_id = self.next_id.wrapping_add(1);
            if self.next_id != 0 && !self.images.contains_key(&u64::from(self.next_id)) {
                return self.next_id;
            }
        }
    }

    fn newest(&self, number: u32) -> u32 {
        let mut found = 0u32;
        let mut sequence = 0u64;
        for (&key, image) in &self.images {
            if image.number == number && image.sequence > sequence {
                found = u32::try_from(key).unwrap_or(0);
                sequence = image.sequence;
            }
        }
        found
    }

    fn remove_data(&mut self, key: u64) {
        self.invalidate_surface(key);
        if let Some(image) = self.images.remove(&key) {
            self.used = self.used.saturating_sub(image.animation.bytes());
        }
    }

    fn lookup(&self, image: u64, id: u32) -> Option<usize> {
        self.placements
            .iter()
            .position(|placement| placement.image == image && (id == 0 || id == placement.id))
    }

    // Cascading removals are resolved before compacting the sorted placement
    // array. Stable uids let a parent move without detaching its descendants.
    fn sweep(&mut self, free_data: bool) {
        let len = self.placements.len();
        for index in 0..len {
            if self.placements[index].removed {
                continue;
            }
            let mut parent = self.placements[index].parent;
            let mut depth = 0usize;
            while let Some(uid) = parent {
                depth += 1;
                if depth > len {
                    break;
                }
                let (removed, next) = match self.placements.iter().find(|item| item.uid == uid) {
                    Some(ancestor) => (ancestor.removed, ancestor.parent),
                    None => break,
                };
                if removed {
                    self.placements[index].removed = true;
                    break;
                }
                parent = next;
            }
        }
        let old = std::mem::take(&mut self.placements);
        let mut kept = Vec::with_capacity(old.len());
        for placement in old {
            if !placement.removed {
                kept.push(placement);
                continue;
            }
            let mut remove = false;
            if let Some(image) = self.images.get_mut(&placement.image) {
                image.refs = image.refs.saturating_sub(1);
                remove = image.refs == 0
                    && (placement.image >= ANONYMOUS || free_data || placement.parent.is_some());
            }
            if remove {
                self.remove_data(placement.image);
            }
        }
        self.placements = kept;
    }

    fn remove_image(&mut self, key: u64) {
        self.invalidate_surface(key);
        let Some(image) = self.images.get(&key) else {
            return;
        };
        if image.refs != 0 {
            for placement in &mut self.placements {
                if placement.image == key {
                    placement.removed = true;
                }
            }
            self.sweep(true);
        } else {
            self.remove_data(key);
        }
    }

    fn reserve(&mut self, bytes: usize) -> Result<(), Error> {
        if bytes > QUOTA {
            return Err(Error::NoSpace);
        }
        while self.images.len() >= MAX_IMAGES
            || self.used.checked_add(bytes).is_none_or(|used| used > QUOTA)
        {
            let mut oldest = None;
            let mut priority = 255u8;
            let mut sequence = u64::MAX;
            for (&key, image) in &self.images {
                let rank = u8::from(image.refs != 0) * 2 + u8::from(!image.transient);
                if rank < priority || (rank == priority && image.sequence < sequence) {
                    oldest = Some(key);
                    priority = rank;
                    sequence = image.sequence;
                }
            }
            let Some(oldest) = oldest else {
                return Err(Error::NoSpace);
            };
            self.remove_image(oldest);
        }
        Ok(())
    }

    fn place(
        &mut self,
        key: u64,
        command: &Command,
        cursor: (usize, usize),
        size: WindowSize,
    ) -> Result<Option<(usize, usize)>, Error> {
        if !self.images.contains_key(&key) {
            return Err(Error::NoImage);
        }
        let old = if command.p != 0 && key < ANONYMOUS {
            self.lookup(key, command.p)
        } else {
            None
        };
        let uid = match old {
            Some(index) => self.placements[index].uid,
            None => self.sequence_id(),
        };
        let cell = CellSize::from_window(size);
        let cursor_point = Point {
            x: i64::try_from(cursor.0).unwrap_or(i64::MAX),
            y: i64::try_from(cursor.1).unwrap_or(i64::MAX),
        };
        let mut placement = {
            let image = self.images.get(&key).ok_or(Error::NoImage)?;
            Placement::init(
                uid,
                key,
                command,
                image.animation.raster(),
                cursor_point,
                cell,
            )?
        };
        if command.parent != 0 {
            let parent_index = self
                .lookup(u64::from(command.parent), command.parent_id)
                .ok_or(Error::NoParent)?;
            let parent_uid = self.placements[parent_index].uid;
            placement.parent = Some(parent_uid);
            let mut current = parent_index;
            let mut depth = 0usize;
            loop {
                if self.placements[current].uid == uid {
                    return Err(Error::Cycle);
                }
                depth += 1;
                if depth > 32 {
                    return Err(Error::TooDeep);
                }
                let Some(next_uid) = self.placements[current].parent else {
                    break;
                };
                let Some(next) = self.placements.iter().position(|item| item.uid == next_uid)
                else {
                    return Err(Error::NoParent);
                };
                current = next;
            }
        }
        if let Some(index) = old {
            self.placements.remove(index);
        } else {
            if self.placements.len() >= MAX_PLACEMENTS {
                return Err(Error::NoSpace);
            }
            let image = self.images.get_mut(&key).ok_or(Error::NoImage)?;
            image.refs = image.refs.saturating_add(1);
        }
        let motion = if command.c_flag != 0 || placement.parent.is_some() || placement.virtual_ {
            None
        } else {
            let geometry = placement.geometry(cell);
            Some((geometry.cols as usize, geometry.rows as usize))
        };
        let mut index = self.placements.len();
        while index > 0 && placement.less_than(&self.placements[index - 1]) {
            index -= 1;
        }
        self.placements.insert(index, placement);
        Ok(motion)
    }

    fn transmit(
        &mut self,
        command: &mut Command,
        payload: &[u8],
        cursor: (usize, usize),
        size: WindowSize,
        colors: &Colors,
    ) -> Result<Option<(usize, usize)>, Error> {
        use base64::Engine as _;
        if command.o != 0 && command.o != b'z' {
            return Err(Error::Unsupported);
        }
        if command.m != 0 && (!payload.len().is_multiple_of(4) || command.t != b'd') {
            return Err(Error::Malformed);
        }
        let padded = payload.len().is_multiple_of(4);
        let bound = decoded_bound(payload.len(), padded).ok_or(Error::Malformed)?;
        if self
            .transfer
            .len()
            .checked_add(bound)
            .is_none_or(|length| length > MAX_IMAGE_BYTES)
        {
            return Err(Error::TooLarge);
        }
        let decoded = if padded {
            base64::engine::general_purpose::STANDARD
                .decode(payload)
                .map_err(|_| Error::Malformed)?
        } else {
            base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(payload)
                .map_err(|_| Error::Malformed)?
        };
        if self
            .transfer
            .len()
            .checked_add(decoded.len())
            .is_none_or(|length| length > MAX_IMAGE_BYTES)
        {
            return Err(Error::TooLarge);
        }
        self.transfer.extend_from_slice(&decoded);
        if command.m != 0 {
            self.pending = Some(command.clone());
            return Ok(None);
        }
        let raster =
            pixels::decode(command.source(), &self.transfer, colors).map_err(Error::Image)?;
        if raster.bytes() > MAX_IMAGE_BYTES {
            return Err(Error::TooLarge);
        }
        if command.a == b'q' {
            return Ok(None);
        }
        if command.a == b'f' {
            if command.i_cap != 0 {
                command.i = self.newest(command.i_cap);
            }
            let key = u64::from(command.i);
            let used = self.used;
            let extra = {
                let Some(image) = self.images.get_mut(&key) else {
                    return Err(Error::NoImage);
                };
                if command.r as usize > image.animation.frames.len() {
                    command.r = 0;
                }
                let extra = if command.r == 0 {
                    image.animation.raster().bytes()
                } else {
                    0
                };
                if used.checked_add(extra).is_none_or(|total| total > QUOTA) {
                    return Err(Error::NoSpace);
                }
                image.animation.add(command, &raster)?;
                if command.r == 0 {
                    command.r = u32::try_from(image.animation.frames.len()).unwrap_or(0);
                }
                extra
            };
            self.invalidate_surface(key);
            self.used = self.used.saturating_add(extra);
            return Ok(None);
        }
        if command.i_cap != 0 {
            command.i = self.assign_id();
        }
        if command.a == b't' && command.i == 0 {
            return Ok(None);
        }
        let sequence = self.sequence_id();
        let key = if command.i == 0 {
            ANONYMOUS.saturating_add(sequence)
        } else {
            u64::from(command.i)
        };
        let cost = raster.bytes();
        self.remove_image(key);
        self.reserve(cost)?;
        self.images.insert(
            key,
            Image {
                number: command.i_cap,
                sequence,
                animation: Animation::new(raster),
                refs: 0,
                transient: command.n_flag & 1 != 0,
            },
        );
        self.used = self.used.saturating_add(cost);
        if command.a == b'T' {
            match self.place(key, command, cursor, size) {
                Ok(motion) => return Ok(motion),
                Err(error) => {
                    self.remove_image(key);
                    return Err(error);
                }
            }
        }
        Ok(None)
    }

    fn dispatch(
        &mut self,
        command: &mut Command,
        payload: &[u8],
        cursor: (usize, usize),
        size: WindowSize,
        colors: &Colors,
        live_grid: Option<&Grid>,
    ) -> Result<Option<(usize, usize)>, Error> {
        match command.a {
            b'T' | b't' | b'q' | b'f' => {
                return self.transmit(command, payload, cursor, size, colors);
            }
            b'p' | b'd' | b'a' | b'c' => {}
            _ => return Err(Error::Malformed),
        }
        if command.i_cap != 0 {
            command.i = self.newest(command.i_cap);
        }
        if command.a == b'p' {
            return self.place(u64::from(command.i), command, cursor, size);
        }
        if command.a == b'd' && command.d != b'f' && command.d != b'F' {
            self.delete(command, cursor, size, live_grid);
            return Ok(None);
        }
        let key = u64::from(command.i);
        match command.a {
            b'a' => {
                let Some(image) = self.images.get_mut(&key) else {
                    return Err(Error::NoImage);
                };
                image.animation.control(command)?;
                self.invalidate_surface(key);
            }
            b'c' => {
                let Some(image) = self.images.get_mut(&key) else {
                    return Err(Error::NoImage);
                };
                image.animation.compose(command)?;
                self.invalidate_surface(key);
            }
            b'd' => {
                let length = {
                    let Some(image) = self.images.get(&key) else {
                        return Err(Error::NoImage);
                    };
                    image.animation.frames.len()
                };
                if length == 1 {
                    if command.r > 1 {
                        return Err(Error::NoImage);
                    }
                    if command.d == b'F' {
                        self.remove_image(key);
                    }
                } else {
                    let number = command.r.max(1);
                    let bytes = {
                        let Some(image) = self.images.get_mut(&key) else {
                            return Err(Error::NoImage);
                        };
                        image.animation.remove(number)?;
                        image.animation.raster().bytes()
                    };
                    self.invalidate_surface(key);
                    self.used = self.used.saturating_sub(bytes);
                }
            }
            _ => return Err(Error::Malformed),
        }
        Ok(None)
    }

    fn delete(
        &mut self,
        command: &Command,
        cursor: (usize, usize),
        size: WindowSize,
        live_grid: Option<&Grid>,
    ) {
        let kind = command.d.to_ascii_lowercase();
        let free = kind != command.d;
        let rows = i64::from(size.num_lines);
        let x = i64::from(command.x) - 1;
        let y = i64::from(command.y) - 1;
        let targeted = matches!(kind, b'i' | b'n' | b'r');
        let cell = CellSize::from_window(size);
        let cursor_x = i64::try_from(cursor.0).unwrap_or(i64::MAX);
        let cursor_y = i64::try_from(cursor.1).unwrap_or(i64::MAX);
        // Relative children of virtual parents resolve against the live
        // screen's placeholder cells for coordinate deletes. Other placement
        // chains use their stored positions without scanning the grid.
        let anchors: HashMap<u64, Point> = if !targeted
            && kind != b'z'
            && self.placements.iter().any(|placement| placement.virtual_)
            && self
                .placements
                .iter()
                .any(|placement| !placement.virtual_ && placement.parent.is_some())
        {
            live_grid
                .map(|grid| {
                    build_spans(&self.placements, 0, grid.cols, grid.rows, |y| {
                        Some(grid.live(y))
                    })
                    .anchors
                })
                .unwrap_or_default()
        } else {
            HashMap::new()
        };
        let len = self.placements.len();
        for index in 0..len {
            if targeted {
                let removed = if kind == b'r' {
                    let image = self.placements[index].image;
                    image >= u64::from(command.x) && image <= u64::from(command.y)
                } else {
                    let placement = &self.placements[index];
                    placement.image == u64::from(command.i)
                        && (command.p == 0 || command.p == placement.id)
                };
                self.placements[index].removed = removed;
                continue;
            }
            if self.placements[index].virtual_ {
                continue;
            }
            let removed = {
                let placement = &self.placements[index];
                if kind == b'z' {
                    placement.z == command.z
                } else if let Some(position) = position_in(&self.placements, placement, &anchors) {
                    let geometry = placement.geometry(cell);
                    let left = position.x;
                    let right = position.x.saturating_add(i64::from(geometry.cols));
                    let top = position.y.saturating_add(i64::from(placement.clip_top));
                    let bottom = position
                        .y
                        .saturating_add(i64::from(geometry.rows))
                        .saturating_sub(i64::from(placement.clip_bottom));
                    let at_x = left <= x && x < right;
                    let at_y = top <= y && y < bottom;
                    match kind {
                        b'a' => top < rows && bottom > 0,
                        b'c' => {
                            left <= cursor_x
                                && cursor_x < right
                                && top <= cursor_y
                                && cursor_y < bottom
                        }
                        b'p' | b'q' => at_x && at_y && (kind != b'q' || placement.z == command.z),
                        b'x' => at_x,
                        b'y' => at_y,
                        _ => false,
                    }
                } else {
                    false
                }
            };
            self.placements[index].removed = removed;
        }
        self.sweep(free);
        if free && targeted && command.p == 0 {
            let keys: Vec<u64> = self
                .images
                .iter()
                .filter_map(|(&key, image)| {
                    let matches = if kind == b'r' {
                        key >= u64::from(command.x) && key <= u64::from(command.y)
                    } else {
                        key == u64::from(command.i)
                    };
                    (matches && image.refs == 0).then_some(key)
                })
                .collect();
            for key in keys {
                self.remove_data(key);
            }
        }
    }

    pub fn clear_visible(&mut self, size: WindowSize, live_grid: Option<&Grid>) {
        let command = Command::default();
        self.delete(&command, (0, 0), size, live_grid);
        self.bump_revision();
    }

    /// Only fully enclosed graphics participate in a margin scroll. Clipping is
    /// recorded in source-relative cell rows, so a reverse scroll cannot reveal
    /// pixels which were previously scrolled out of the region.
    pub fn scroll(
        &mut self,
        top: usize,
        bottom: usize,
        delta: i32,
        full: bool,
        history: usize,
        size: WindowSize,
    ) {
        let top_i = i64::try_from(top).unwrap_or(i64::MAX);
        let bottom_i = i64::try_from(bottom).unwrap_or(i64::MAX);
        let history_i = i64::try_from(history.min(i64::MAX as usize)).unwrap_or(i64::MAX);
        let first = if full { -history_i } else { top_i };
        let cell = CellSize::from_window(size);
        let mut removed = false;
        for placement in &mut self.placements {
            if placement.virtual_ || placement.parent.is_some() {
                continue;
            }
            let Some(mut position) = placement.position else {
                continue;
            };
            let height = i64::from(placement.geometry(cell).rows);
            let clip_top = i64::from(placement.clip_top);
            let clip_bottom = i64::from(placement.clip_bottom);
            let end = position.y.saturating_add(height);
            if !full
                && (position.y.saturating_add(clip_top) < top_i
                    || end.saturating_sub(clip_bottom) > bottom_i)
            {
                continue;
            }
            position.y = position.y.saturating_sub(i64::from(delta));
            let end = position.y.saturating_add(height);
            placement.position = Some(position);
            if end <= first || position.y >= bottom_i {
                placement.removed = true;
                removed = true;
                continue;
            }
            let needed_top = first.saturating_sub(position.y);
            if needed_top > 0 {
                let needed = u32::try_from(needed_top).unwrap_or(u32::MAX);
                placement.clip_top = placement.clip_top.max(needed);
            }
            if !full {
                let needed_bottom = end.saturating_sub(bottom_i);
                if needed_bottom > 0 {
                    let needed = u32::try_from(needed_bottom).unwrap_or(u32::MAX);
                    placement.clip_bottom = placement.clip_bottom.max(needed);
                }
            }
            if i64::from(placement.clip_top).saturating_add(i64::from(placement.clip_bottom))
                >= height
            {
                placement.removed = true;
                removed = true;
            }
        }
        if removed {
            self.sweep(false);
        }
        self.bump_revision();
    }

    pub fn tick(&mut self, now: Instant) -> (bool, Option<Instant>) {
        let mut dirty = false;
        let mut next = None;
        let images = &mut self.images;
        let cache = self.surface_cache.get_mut();
        for (&key, image) in images.iter_mut() {
            if image.refs == 0 {
                continue;
            }
            let previous = image.animation.current_frame();
            if let Some(deadline) = image.animation.tick(now) {
                next = Some(match next {
                    Some(existing) if existing <= deadline => existing,
                    _ => deadline,
                });
            }
            if previous != image.animation.current_frame() {
                dirty = true;
                cache.remove(key);
            }
        }
        if dirty {
            self.bump_revision();
        }
        (dirty, next)
    }

    fn cached_surface(
        &self,
        cache: &mut SurfaceCache,
        transient: &mut HashMap<u64, ImageSurface>,
        key: u64,
    ) -> Result<Option<ImageSurface>, Box<dyn StdError>> {
        let Some(image) = self.images.get(&key) else {
            cache.remove(key);
            transient.remove(&key);
            return Ok(None);
        };
        if let Some(surface) = cache.get(key) {
            return Ok(Some(surface.clone()));
        }
        if let Some(surface) = transient.get(&key) {
            return Ok(Some(surface.clone()));
        }
        let surface = placement::image_surface(image.animation.raster())?;
        if cache.fits(surface_bytes(&surface)) {
            return Ok(cache.insert(key, surface).cloned());
        }
        transient.insert(key, surface);
        Ok(transient.get(&key).cloned())
    }

    pub fn paint(
        &self,
        cr: &Context,
        layer: Layer,
        term: &Terminal,
    ) -> Result<(), Box<dyn StdError>> {
        if !self
            .placements
            .iter()
            .any(|placement| placement.layer() == layer)
        {
            return Ok(());
        }
        let cols = usize::from(term.size.num_cols);
        let rows = usize::from(term.size.num_lines);
        let view = term.view();
        let cell = CellSize::from_window(term.size);
        let needs_layout = cols > 0
            && rows > 0
            && self.placements.iter().any(|placement| placement.virtual_)
            && self.placements.iter().any(|placement| {
                placement.layer() == layer && (placement.virtual_ || placement.parent.is_some())
            });
        let layout = if needs_layout {
            build_spans(&self.placements, view, cols, rows, |y| {
                if y < rows { Some(term.row(y)) } else { None }
            })
        } else {
            VirtualLayout::default()
        };
        cr.save()?;
        let result = (|| -> Result<(), Box<dyn StdError>> {
            cr.rectangle(
                0.0,
                0.0,
                cols as f64 * f64::from(cell.width),
                rows as f64 * f64::from(cell.height),
            );
            cr.clip();
            let mut cache = self.surface_cache.borrow_mut();
            let mut transient = HashMap::new();
            for (index, item) in self.placements.iter().enumerate() {
                if item.layer() != layer {
                    continue;
                }
                let geometry = item.geometry(cell);
                if item.virtual_ {
                    let Some(spans) = layout.spans.get(&index) else {
                        continue;
                    };
                    if !spans
                        .iter()
                        .any(|span| span.row < geometry.rows && span.column < geometry.cols)
                    {
                        continue;
                    }
                    let Some(surface) =
                        self.cached_surface(&mut cache, &mut transient, item.image)?
                    else {
                        continue;
                    };
                    for span in spans {
                        if span.row >= geometry.rows || span.column >= geometry.cols {
                            continue;
                        }
                        cr.save()?;
                        let draw_result = (|| -> Result<(), Box<dyn StdError>> {
                            cr.set_antialias(Antialias::None);
                            cr.rectangle(
                                span.x as f64 * f64::from(cell.width),
                                span.y as f64 * f64::from(cell.height),
                                span.count as f64 * f64::from(cell.width),
                                f64::from(cell.height),
                            );
                            cr.clip();
                            let point = Point {
                                x: i64::try_from(span.x)
                                    .unwrap_or(i64::MAX)
                                    .saturating_sub(i64::from(span.column)),
                                y: i64::try_from(span.y)
                                    .unwrap_or(i64::MAX)
                                    .saturating_sub(i64::from(span.row)),
                            };
                            item.draw(cr, &surface, point, cell, &geometry)?;
                            Ok(())
                        })();
                        let restore = cr.restore();
                        draw_result?;
                        restore?;
                    }
                } else {
                    let Some(mut position) = position_in(&self.placements, item, &layout.anchors)
                    else {
                        continue;
                    };
                    position.y = position
                        .y
                        .saturating_add(i64::try_from(view).unwrap_or(i64::MAX));
                    let cols_i = i64::try_from(cols).unwrap_or(i64::MAX);
                    let rows_i = i64::try_from(rows).unwrap_or(i64::MAX);
                    let end_x = position.x.saturating_add(i64::from(geometry.cols));
                    let end_y = position.y.saturating_add(i64::from(geometry.rows));
                    if position.x >= cols_i || position.y >= rows_i || end_x <= 0 || end_y <= 0 {
                        continue;
                    }
                    let Some(surface) =
                        self.cached_surface(&mut cache, &mut transient, item.image)?
                    else {
                        continue;
                    };
                    item.draw(cr, &surface, position, cell, &geometry)?;
                }
            }
            Ok(())
        })();
        let restore = cr.restore();
        result?;
        restore?;
        Ok(())
    }

    pub fn execute(
        &mut self,
        apc: &[u8],
        cursor: (usize, usize),
        size: WindowSize,
        colors: &Colors,
        replies: &mut Vec<u8>,
        live_grid: Option<&Grid>,
    ) -> Option<(usize, usize)> {
        self.bump_revision();
        let result = self.execute_inner(apc, cursor, size, colors, replies, live_grid);
        if self.pending.is_none() {
            self.cancel();
        }
        result
    }

    fn execute_inner(
        &mut self,
        apc: &[u8],
        cursor: (usize, usize),
        size: WindowSize,
        colors: &Colors,
        replies: &mut Vec<u8>,
        live_grid: Option<&Grid>,
    ) -> Option<(usize, usize)> {
        let split = apc
            .iter()
            .position(|&byte| byte == b';')
            .unwrap_or(apc.len());
        let control = &apc[..split];
        let payload = if split == apc.len() {
            &[][..]
        } else {
            &apc[split + 1..]
        };
        let mut command = Command::default();
        if let Err(error) = command.parse(control) {
            if let Some(original) = self.pending.take() {
                command = original;
            }
            self.cancel();
            command.reply(replies, Some(error));
            return None;
        }
        if command.e != 0 {
            command.reply(replies, None);
            return None;
        }
        if let Some(original) = self.pending.take() {
            if Command::is_continuation(control, original.a == b'f') {
                let more = command.m;
                let quiet = command.q;
                command = original;
                command.m = more;
                if quiet != 0 {
                    command.q = quiet;
                }
            } else {
                self.cancel();
            }
        }
        let motion = match self.dispatch(&mut command, payload, cursor, size, colors, live_grid) {
            Ok(motion) => motion,
            Err(error) => {
                command.reply(replies, Some(error));
                return None;
            }
        };
        if self.pending.is_none() && command.a != b'd' && command.a != b'a' {
            command.reply(replies, None);
        }
        motion
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const COLORS: Colors = [None; 259];
    const RED: &[u8] = b"a=T,f=24,i=42,s=1,v=1,C=1;/wAA";

    fn window(cols: u16, rows: u16) -> WindowSize {
        WindowSize {
            num_cols: cols,
            num_lines: rows,
            cell_width: 8,
            cell_height: 16,
        }
    }

    fn run(
        graphics: &mut Graphics,
        apc: &[u8],
        cursor: (usize, usize),
        size: WindowSize,
        replies: &mut Vec<u8>,
    ) -> Option<(usize, usize)> {
        graphics.execute(apc, cursor, size, &COLORS, replies, None)
    }

    fn text(replies: &[u8]) -> String {
        String::from_utf8_lossy(replies).into_owned()
    }

    fn pixel_at(surface: &mut ImageSurface, x: usize, y: usize) -> u32 {
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface.data().unwrap();
        let offset = y * stride + x * 4;
        u32::from_ne_bytes(data[offset..offset + 4].try_into().unwrap())
    }

    fn paint_layer(term: &Terminal, surface: &mut ImageSurface, layer: Layer) {
        surface.data().unwrap().fill(0);
        let cr = Context::new(&*surface).unwrap();
        term.graphics().paint(&cr, layer, term).unwrap();
    }

    #[test]
    fn query_precedes_storage_and_does_not_replace() {
        let size = window(10, 5);
        let mut graphics = Graphics::default();
        let mut replies = Vec::new();
        assert_eq!(run(&mut graphics, RED, (0, 0), size, &mut replies), None);
        assert_eq!(
            run(
                &mut graphics,
                b"i=42,s=1,v=1,a=q,t=d,f=24;AAAA",
                (0, 0),
                size,
                &mut replies,
            ),
            None
        );
        assert_eq!(replies, b"\x1b_Gi=42;OK\x1b\\\x1b_Gi=42;OK\x1b\\");
        assert_eq!(graphics.images.len(), 1);
        assert_eq!(graphics.placements.len(), 1);
        assert_eq!(
            graphics.images.get(&42).unwrap().animation.raster().pixels[0],
            0xffff_0000
        );
    }

    #[test]
    fn chunks_commit_at_final_cursor_and_queries_do_not_interrupt() {
        let size = window(12, 4);
        let mut graphics = Graphics::default();
        let mut replies = Vec::new();
        assert_eq!(
            run(
                &mut graphics,
                b"a=T,i=1,m=1,s=2,v=1,f=24,p=3;/wAA",
                (0, 0),
                size,
                &mut replies,
            ),
            None
        );
        assert!(graphics.images.is_empty());
        assert!(graphics.placements.is_empty());
        assert!(replies.is_empty());
        assert_eq!(
            run(
                &mut graphics,
                b"a=q,i=31,e=T,C=1,U=1",
                (0, 0),
                size,
                &mut replies,
            ),
            None
        );
        assert_eq!(
            run(&mut graphics, b"m=0;AAAA", (4, 2), size, &mut replies),
            Some((1, 1))
        );
        assert_eq!(
            text(&replies),
            "\x1b_Gi=31,e=T,C=1,U=1;OK\x1b\\\x1b_Gi=1,p=3;OK\x1b\\"
        );
        assert_eq!(graphics.placements.len(), 1);
        let placement = &graphics.placements[0];
        assert_eq!(placement.position, Some(Point { x: 4, y: 2 }));
        assert_eq!(placement.image, 1);
        assert_eq!(placement.id, 3);
        assert!(graphics.pending.is_none());
        assert!(graphics.transfer.is_empty());
    }

    #[test]
    fn delete_aborts_pending_transfer_and_clears_visible() {
        let size = window(12, 4);
        let mut graphics = Graphics::default();
        let mut replies = Vec::new();
        run(
            &mut graphics,
            b"a=T,i=5,s=1,v=1,f=24,C=1;AAAA",
            (0, 0),
            size,
            &mut replies,
        );
        assert_eq!(graphics.placements.len(), 1);
        replies.clear();
        run(
            &mut graphics,
            b"a=t,i=3,s=2,v=1,f=24,m=1;AAAA",
            (0, 0),
            size,
            &mut replies,
        );
        assert!(graphics.pending.is_some());
        assert_eq!(graphics.transfer.len(), 3);
        run(&mut graphics, b"a=d", (0, 0), size, &mut replies);
        assert!(graphics.pending.is_none());
        assert!(graphics.transfer.is_empty());
        assert!(graphics.placements.is_empty());
        assert!(graphics.images.contains_key(&5));
        run(&mut graphics, b"m=0;AAAA", (0, 0), size, &mut replies);
        assert!(!graphics.images.contains_key(&3));
        assert!(replies.is_empty());
    }

    #[test]
    fn image_numbers_replacement_soft_hard_delete_and_quiet_errors() {
        let size = window(12, 4);
        let mut graphics = Graphics::default();
        let mut replies = Vec::new();
        run(
            &mut graphics,
            b"I=5,s=1,v=1,f=24;AAAA",
            (0, 0),
            size,
            &mut replies,
        );
        run(
            &mut graphics,
            b"I=5,s=1,v=1,f=24;/wAA",
            (0, 0),
            size,
            &mut replies,
        );
        assert_eq!(
            text(&replies),
            "\x1b_Gi=1,I=5;OK\x1b\\\x1b_Gi=2,I=5;OK\x1b\\"
        );
        assert_eq!(graphics.newest(5), 2);
        replies.clear();
        assert_eq!(
            run(
                &mut graphics,
                b"a=p,I=5,p=4,q=1",
                (0, 0),
                size,
                &mut replies
            ),
            Some((1, 1))
        );
        assert_eq!(graphics.placements.len(), 1);
        assert_eq!(graphics.placements[0].image, 2);
        assert_eq!(graphics.placements[0].id, 4);
        assert!(replies.is_empty());
        let motion = run(
            &mut graphics,
            b"a=p,i=2,p=4,q=1,c=2",
            (0, 0),
            size,
            &mut replies,
        );
        assert!(motion.is_some());
        assert_eq!(graphics.placements.len(), 1);
        assert_eq!(graphics.placements[0].image, 2);
        assert_eq!(graphics.placements[0].cols, 2);
        assert_eq!(graphics.placements[0].position, Some(Point { x: 0, y: 0 }));
        run(&mut graphics, b"a=d,d=n,I=5", (0, 0), size, &mut replies);
        assert!(graphics.placements.is_empty());
        assert_eq!(graphics.images.len(), 2);
        run(&mut graphics, b"a=p,i=2,q=1", (0, 0), size, &mut replies);
        assert_eq!(graphics.placements.len(), 1);
        run(&mut graphics, b"a=d,d=I,i=2", (0, 0), size, &mut replies);
        assert!(graphics.placements.is_empty());
        assert_eq!(graphics.images.len(), 1);
        assert!(graphics.images.contains_key(&1));
        replies.clear();
        run(&mut graphics, b"a=p,i=2,q=2", (0, 0), size, &mut replies);
        assert!(replies.is_empty());
        run(&mut graphics, b"a=p,i=2,q=1", (0, 0), size, &mut replies);
        assert_eq!(
            text(&replies),
            "\x1b_Gi=2;ENOENT:Image or frame not found\x1b\\"
        );
        replies.clear();
        run(&mut graphics, RED, (0, 0), size, &mut replies);
        run(
            &mut graphics,
            b"i=42,s=1,v=1,f=24;AAAA",
            (0, 0),
            size,
            &mut replies,
        );
        assert!(graphics.placements.is_empty());
        assert_eq!(
            graphics.images.get(&42).unwrap().animation.raster().pixels[0],
            0xff00_0000
        );
    }

    #[test]
    fn invalid_payloads_and_conflicting_identifiers_do_not_corrupt() {
        let size = window(10, 4);
        let mut graphics = Graphics::default();
        let mut replies = Vec::new();
        run(&mut graphics, RED, (0, 0), size, &mut replies);
        replies.clear();
        run(
            &mut graphics,
            b"a=t,i=42,s=1,v=1;====",
            (0, 0),
            size,
            &mut replies,
        );
        run(&mut graphics, b"i=42,I=9;AAAA", (0, 0), size, &mut replies);
        assert_eq!(text(&replies).matches("EINVAL:").count(), 2);
        assert_eq!(
            graphics.images.get(&42).unwrap().animation.raster().pixels[0],
            0xffff_0000
        );
        replies.clear();
        run(
            &mut graphics,
            b"a=q,i=4294967295,f=32,s=4294967295,v=4294967295;AAAA",
            (0, 0),
            size,
            &mut replies,
        );
        assert!(text(&replies).contains("i=4294967295;E"));
    }

    #[test]
    fn virtual_spans_inherit_columns_and_relative_placements_follow_parent() {
        let size = window(10, 4);
        let mut graphics = Graphics::default();
        let mut replies = Vec::new();
        run(
            &mut graphics,
            b"a=T,i=42,p=6,U=1,c=2,r=1,s=1,v=1,f=24;AAAA",
            (0, 0),
            size,
            &mut replies,
        );
        run(
            &mut graphics,
            b"a=T,i=7,p=1,P=42,Q=6,H=1,s=1,v=1,f=24;/wAA",
            (0, 0),
            size,
            &mut replies,
        );
        assert_eq!(graphics.images.len(), 2);
        assert_eq!(graphics.placements.len(), 2);
        assert!(!graphics.has_absolute());
        assert!(!graphics.is_empty());
        let mut row = Row::new(10);
        for cell in &mut row.cells[..2] {
            cell.ch = '\u{10eeee}';
            cell.style.fg = Color::Indexed(42);
            cell.style.underline_color = Color::Indexed(6);
        }
        row.cells[0].extra.push('\u{305}');
        let layout = build_spans(&graphics.placements, 0, 10, 1, |y| (y == 0).then_some(&row));
        let virtual_index = graphics
            .placements
            .iter()
            .position(|placement| placement.virtual_)
            .unwrap();
        let spans = layout.spans.get(&virtual_index).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].count, 2);
        assert_eq!(spans[0].column, 0);
        assert_eq!(
            layout.anchors.get(&graphics.placements[virtual_index].uid),
            Some(&Point { x: 0, y: 0 })
        );
        let relative_index = graphics
            .placements
            .iter()
            .position(|placement| !placement.virtual_)
            .unwrap();
        assert_eq!(
            position_in(
                &graphics.placements,
                &graphics.placements[relative_index],
                &layout.anchors,
            ),
            Some(Point { x: 1, y: 0 })
        );
        assert_eq!(
            position_in(
                &graphics.placements,
                &graphics.placements[relative_index],
                &HashMap::new(),
            ),
            None
        );
        replies.clear();
        run(
            &mut graphics,
            b"a=p,i=42,p=6,P=7,Q=1",
            (0, 0),
            size,
            &mut replies,
        );
        assert!(text(&replies).contains("ECYCLE:"));
        run(&mut graphics, b"a=d,d=I,i=42", (0, 0), size, &mut replies);
        assert!(graphics.images.is_empty());
        assert!(graphics.placements.is_empty());
    }

    #[test]
    fn right_edge_c_1_and_motion() {
        let size = window(10, 5);
        let mut graphics = Graphics::default();
        let mut replies = Vec::new();
        assert_eq!(run(&mut graphics, RED, (0, 0), size, &mut replies), None);
        assert_eq!(
            run(
                &mut graphics,
                b"a=p,i=42,q=2,c=7,r=2",
                (3, 1),
                size,
                &mut replies,
            ),
            Some((7, 2))
        );
        assert_eq!(
            run(
                &mut graphics,
                b"a=p,i=42,q=2,C=1,c=10,r=5",
                (3, 1),
                size,
                &mut replies,
            ),
            None
        );
        let mut absolute = Graphics::default();
        run(
            &mut absolute,
            b"a=T,i=1,s=1,v=1,f=24,C=1;AAAA",
            (0, 0),
            size,
            &mut replies,
        );
        assert!(absolute.has_absolute());
    }

    #[test]
    fn frame_acknowledgements_and_playback_do_not_echo_transport_keys() {
        let size = window(10, 5);
        let mut graphics = Graphics::default();
        let mut replies = Vec::new();
        run(&mut graphics, RED, (0, 0), size, &mut replies);
        replies.clear();
        run(
            &mut graphics,
            b"a=f,i=42,s=1,v=1,f=24;AP8A",
            (0, 0),
            size,
            &mut replies,
        );
        assert_eq!(text(&replies), "\x1b_Gi=42,r=2;OK\x1b\\");
        replies.clear();
        run(&mut graphics, b"a=a,i=42,c=2", (0, 0), size, &mut replies);
        assert!(replies.is_empty());
        assert_eq!(
            graphics.images.get(&42).unwrap().animation.raster().pixels[0],
            0xff00_ff00
        );
    }

    #[test]
    fn tick_reports_frame_changes_and_next_deadline() {
        let size = window(10, 5);
        let mut graphics = Graphics::default();
        let mut replies = Vec::new();
        run(&mut graphics, RED, (0, 0), size, &mut replies);
        run(
            &mut graphics,
            b"a=f,i=42,s=1,v=1,f=24;AP8A",
            (0, 0),
            size,
            &mut replies,
        );
        run(
            &mut graphics,
            b"a=a,i=42,r=2,c=1,s=3,v=2,z=10",
            (0, 0),
            size,
            &mut replies,
        );
        let start = Instant::now();
        let (dirty, next) = graphics.tick(start);
        assert!(dirty);
        assert_eq!(next, Some(start + Duration::from_millis(10)));
        let (dirty, next) = graphics.tick(start + Duration::from_millis(10));
        assert!(!dirty);
        assert_eq!(next, None);
        let (dirty, next) = graphics.tick(start + Duration::from_millis(50));
        assert!(!dirty);
        assert_eq!(next, None);
    }

    #[test]
    fn scroll_clipping_and_clear_visible() {
        let size = window(10, 5);
        let mut graphics = Graphics::default();
        let mut replies = Vec::new();
        run(
            &mut graphics,
            b"a=T,i=7,q=1,s=1,v=1,f=24,c=1,r=2;AAAA",
            (0, 2),
            size,
            &mut replies,
        );
        assert_eq!(graphics.placements.len(), 1);
        graphics.scroll(2, 4, 1, false, 0, size);
        assert_eq!(graphics.placements.len(), 1);
        assert_eq!(graphics.placements[0].position.unwrap().y, 1);
        assert_eq!(graphics.placements[0].clip_top, 1);
        graphics.scroll(2, 4, -1, false, 0, size);
        assert_eq!(graphics.placements.len(), 1);
        assert_eq!(graphics.placements[0].position.unwrap().y, 2);
        assert_eq!(graphics.placements[0].clip_top, 1);
        graphics.scroll(2, 4, 2, false, 0, size);
        assert!(graphics.placements.is_empty());

        let mut history = Graphics::default();
        run(
            &mut history,
            b"a=T,i=42,q=1,s=1,v=1,f=24,C=1;/wAA",
            (0, 0),
            window(10, 2),
            &mut replies,
        );
        history.scroll(0, 2, 1, true, 1, window(10, 2));
        assert_eq!(history.placements.len(), 1);
        assert_eq!(history.placements[0].position.unwrap().y, -1);
        history.clear_visible(window(10, 2), None);
        assert_eq!(history.placements.len(), 1);
        history.scroll(0, 2, 0, true, 0, window(10, 2));
        assert!(history.placements.is_empty());
        assert!(history.images.contains_key(&42));

        let mut visible = Graphics::default();
        run(
            &mut visible,
            b"a=T,i=42,q=1,s=1,v=1,f=24,C=1;/wAA",
            (0, 0),
            window(10, 2),
            &mut replies,
        );
        visible.clear_visible(window(10, 2), None);
        assert!(visible.placements.is_empty());
    }

    #[test]
    fn failed_chunks_and_failed_placements_release_resources() {
        let size = window(10, 4);
        let mut graphics = Graphics::default();
        let mut replies = Vec::new();
        run(
            &mut graphics,
            b"a=T,i=5,m=1,s=2,v=1,f=24;AAAA",
            (0, 0),
            size,
            &mut replies,
        );
        assert!(graphics.pending.is_some());
        assert_eq!(graphics.transfer.len(), 3);
        run(&mut graphics, b"bad", (0, 0), size, &mut replies);
        assert!(graphics.pending.is_none());
        assert!(graphics.transfer.is_empty());
        assert_eq!(
            text(&replies),
            "\x1b_Gi=5;EINVAL:Invalid graphics command or data\x1b\\"
        );
        assert!(graphics.images.is_empty());
        replies.clear();
        run(
            &mut graphics,
            b"a=T,i=6,m=1,s=1,v=1,f=24;/wAA",
            (0, 0),
            size,
            &mut replies,
        );
        run(&mut graphics, b"m=0;AAAA", (0, 0), size, &mut replies);
        assert!(text(&replies).contains("ENODATA:"));
        assert!(graphics.pending.is_none());
        assert!(graphics.transfer.is_empty());
        assert!(graphics.images.is_empty());
        replies.clear();
        run(
            &mut graphics,
            b"a=T,i=9,s=1,v=1,f=24,p=3,x=5;AAAA",
            (0, 0),
            size,
            &mut replies,
        );
        assert!(text(&replies).contains("i=9,p=3;EINVAL:"));
        assert!(graphics.images.is_empty());
        assert!(graphics.placements.is_empty());
        assert_eq!(graphics.used, 0);
    }

    #[test]
    fn paint_draws_absolute_virtual_and_relative_images() {
        use pangocairo::cairo::Format;

        let size = window(4, 2);
        let width = i32::from(size.num_cols) * i32::from(size.cell_width);
        let height = i32::from(size.num_lines) * i32::from(size.cell_height);
        let virtual_image = b"\x1b_Ga=T,i=42,p=6,U=1,c=2,r=1,s=1,v=1,f=24,C=1;/wAA\x1b\\";
        let child_image = b"\x1b_Ga=T,i=7,p=1,P=42,Q=6,H=1,z=1,s=1,v=1,f=24,c=1,r=1,C=1;AP8A\x1b\\";
        let placeholders = "\x1b[38;5;42;58;5;6m\u{10eeee}\u{305}\u{10eeee}";

        let mut term = Terminal::new(size);
        term.feed(b"\x1b_Ga=T,i=42,s=1,v=1,f=24,c=1,r=1,C=1;/wAA\x1b\\");
        let mut surface = ImageSurface::create(Format::ARgb32, width, height).unwrap();
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 0, 0), 0xffff_0000);
        assert_eq!(pixel_at(&mut surface, 7, 15), 0xffff_0000);
        assert_eq!(pixel_at(&mut surface, 8, 0), 0);

        let mut virtual_surface = ImageSurface::create(Format::ARgb32, width, height).unwrap();
        let mut virtual_term = Terminal::new(size);
        virtual_term.feed(virtual_image);
        virtual_term.feed(placeholders.as_bytes());
        virtual_term.feed(child_image);
        paint_layer(&virtual_term, &mut virtual_surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut virtual_surface, 4, 8), 0xffff_0000);
        assert_eq!(pixel_at(&mut virtual_surface, 12, 8), 0xff00_ff00);
        assert_eq!(pixel_at(&mut virtual_surface, 16, 0), 0);

        // A coordinate delete that misses the child leaves it intact.
        virtual_term.feed(b"\x1b_Ga=d,d=p,x=1,y=1\x1b\\");
        paint_layer(&virtual_term, &mut virtual_surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut virtual_surface, 4, 8), 0xffff_0000);
        assert_eq!(pixel_at(&mut virtual_surface, 12, 8), 0xff00_ff00);

        // The live placeholder anchor locates the child at column 2.
        virtual_term.feed(b"\x1b_Ga=d,d=p,x=2,y=1\x1b\\");
        paint_layer(&virtual_term, &mut virtual_surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut virtual_surface, 4, 8), 0xffff_0000);
        assert_eq!(pixel_at(&mut virtual_surface, 12, 8), 0xffff_0000);
        assert!(virtual_term.graphics().has_placeholder_dependency());

        let mut clear_term = Terminal::new(size);
        clear_term.feed(virtual_image);
        clear_term.feed(placeholders.as_bytes());
        clear_term.feed(child_image);
        // Clear screen uses the live grid and keeps the virtual template while
        // removing its visible child.
        clear_term.feed(b"\x1b[2J");
        assert!(clear_term.graphics().has_placeholder_dependency());
        clear_term.feed(b"\x1b[1;1H");
        clear_term.feed(placeholders.as_bytes());
        paint_layer(&clear_term, &mut virtual_surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut virtual_surface, 4, 8), 0xffff_0000);
        assert_eq!(pixel_at(&mut virtual_surface, 12, 8), 0xffff_0000);

        // Re-place the child and verify d=a also removes it by coordinates.
        clear_term.feed(child_image);
        paint_layer(&clear_term, &mut virtual_surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut virtual_surface, 12, 8), 0xff00_ff00);
        clear_term.feed(b"\x1b_Ga=d,d=a\x1b\\");
        paint_layer(&clear_term, &mut virtual_surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut virtual_surface, 4, 8), 0xffff_0000);
        assert_eq!(pixel_at(&mut virtual_surface, 12, 8), 0xffff_0000);
        assert!(clear_term.graphics().has_placeholder_dependency());

        // Move the placeholder cells two columns right; the child follows the
        // new anchor and coordinate deletes must use the current position.
        clear_term.feed(child_image);
        clear_term.feed(b"\x1b[1;1H  ");
        clear_term.feed(placeholders.as_bytes());
        paint_layer(&clear_term, &mut virtual_surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut virtual_surface, 4, 8), 0);
        assert_eq!(pixel_at(&mut virtual_surface, 12, 8), 0);
        assert_eq!(pixel_at(&mut virtual_surface, 20, 8), 0xffff_0000);
        assert_eq!(pixel_at(&mut virtual_surface, 28, 8), 0xff00_ff00);

        clear_term.feed(b"\x1b_Ga=d,d=p,x=2,y=1\x1b\\");
        paint_layer(&clear_term, &mut virtual_surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut virtual_surface, 20, 8), 0xffff_0000);
        assert_eq!(pixel_at(&mut virtual_surface, 28, 8), 0xff00_ff00);

        clear_term.feed(b"\x1b_Ga=d,d=p,x=4,y=1\x1b\\");
        paint_layer(&clear_term, &mut virtual_surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut virtual_surface, 20, 8), 0xffff_0000);
        assert_eq!(pixel_at(&mut virtual_surface, 28, 8), 0xffff_0000);
        assert!(clear_term.graphics().has_placeholder_dependency());

        // Coordinate deletes use the live screen while the user views history.
        let mut history_term = Terminal::new(size);
        history_term.feed(b"a\r\nb\r\nc\r\n");
        history_term.feed(b"\x1b[2;1H");
        history_term.feed(virtual_image);
        history_term.feed(placeholders.as_bytes());
        history_term.feed(child_image);
        history_term.scroll(1);
        assert_eq!(history_term.view(), 1);
        history_term.feed(b"\x1b_Ga=d,d=p,x=2,y=2\x1b\\");
        history_term.scroll(-1);
        paint_layer(&history_term, &mut virtual_surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut virtual_surface, 4, 24), 0xffff_0000);
        assert_eq!(pixel_at(&mut virtual_surface, 12, 24), 0xffff_0000);
        assert!(history_term.graphics().has_placeholder_dependency());
    }

    #[test]
    fn paint_cache_reuses_surfaces_and_invalidates_images() {
        use pangocairo::cairo::Format;

        let size = window(4, 2);
        let width = i32::from(size.num_cols) * i32::from(size.cell_width);
        let height = i32::from(size.num_lines) * i32::from(size.cell_height);
        let mut term = Terminal::new(size);
        term.feed(b"\x1b_Ga=T,i=42,s=1,v=1,f=24,c=1,r=1,C=1;/wAA\x1b\\");
        let mut surface = ImageSurface::create(Format::ARgb32, width, height).unwrap();

        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 7, 15), 0xffff_0000);
        let (first_bytes, first_clock) = {
            let cache = term.graphics().surface_cache.borrow();
            assert_eq!(cache.entries.len(), 1);
            assert!(cache.entries.contains_key(&42));
            assert!(cache.bytes > 0);
            assert!(cache.bytes <= SURFACE_CACHE_BYTES);
            (cache.bytes, cache.clock)
        };

        paint_layer(&term, &mut surface, Layer::AboveText);
        {
            let cache = term.graphics().surface_cache.borrow();
            assert_eq!(cache.entries.len(), 1);
            assert_eq!(cache.bytes, first_bytes);
            assert_eq!(cache.clock, first_clock + 1);
        }

        paint_layer(&term, &mut surface, Layer::BelowText);
        assert_eq!(
            term.graphics().surface_cache.borrow().clock,
            first_clock + 1
        );

        let colors: Colors = [None; 259];
        let mut replies = Vec::new();
        term.graphics_mut().execute(
            b"a=T,i=9,s=1,v=1,f=24,C=1,c=1,r=1;AP8A",
            (10, 10),
            size,
            &colors,
            &mut replies,
            None,
        );
        paint_layer(&term, &mut surface, Layer::AboveText);
        {
            let cache = term.graphics().surface_cache.borrow();
            assert!(!cache.entries.contains_key(&9));
            assert!(cache.entries.contains_key(&42));
        }

        term.feed(b"\x1b_Ga=T,i=42,s=1,v=1,f=24,c=1,r=1,C=1;AP8A\x1b\\");
        {
            let cache = term.graphics().surface_cache.borrow();
            assert!(cache.entries.is_empty());
            assert_eq!(cache.bytes, 0);
        }
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 7, 15), 0xff00_ff00);
        assert!(
            term.graphics()
                .surface_cache
                .borrow()
                .entries
                .contains_key(&42)
        );

        term.feed(b"\x1b_Ga=d,d=I,i=42\x1b\\");
        {
            let cache = term.graphics().surface_cache.borrow();
            assert!(!cache.entries.contains_key(&42));
            assert_eq!(cache.bytes, 0);
        }
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert!(term.graphics().surface_cache.borrow().entries.is_empty());
    }

    #[test]
    fn paint_cache_invalidates_recolor_and_frame_changes() {
        use pangocairo::cairo::Format;

        let size = window(2, 1);
        let width = i32::from(size.num_cols) * i32::from(size.cell_width);
        let height = i32::from(size.num_lines) * i32::from(size.cell_height);
        let mut term = Terminal::new(size);
        let mut colors: Colors = [None; 259];
        colors[1] = Some(0xff0000);
        let mut replies = Vec::new();
        term.graphics_mut().execute(
            b"a=T,i=7,s=1,v=1,f=8,C=1,c=1,r=1;AQ==",
            (0, 0),
            size,
            &colors,
            &mut replies,
            None,
        );
        let mut surface = ImageSurface::create(Format::ARgb32, width, height).unwrap();
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 0, 0), 0xffff_0000);
        assert!(
            term.graphics()
                .surface_cache
                .borrow()
                .entries
                .contains_key(&7)
        );

        colors[1] = Some(0x00ff00);
        term.graphics_mut().recolor(&colors);
        {
            let cache = term.graphics().surface_cache.borrow();
            assert!(cache.entries.is_empty());
            assert_eq!(cache.bytes, 0);
        }
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 0, 0), 0xff00_ff00);
        assert!(
            term.graphics()
                .surface_cache
                .borrow()
                .entries
                .contains_key(&7)
        );

        let size = window(4, 2);
        let width = i32::from(size.num_cols) * i32::from(size.cell_width);
        let height = i32::from(size.num_lines) * i32::from(size.cell_height);
        let mut term = Terminal::new(size);
        term.feed(b"\x1b_Ga=T,i=42,s=1,v=1,f=24,c=1,r=1,C=1;/wAA\x1b\\");
        term.feed(b"\x1b_Ga=f,i=42,s=1,v=1,f=24;AP8A\x1b\\");
        term.feed(b"\x1b_Ga=a,i=42,r=2,z=5,c=1,s=3\x1b\\");
        let mut surface = ImageSurface::create(Format::ARgb32, width, height).unwrap();
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 0, 0), 0xffff_0000);
        assert!(
            term.graphics()
                .surface_cache
                .borrow()
                .entries
                .contains_key(&42)
        );

        let start = Instant::now();
        let (dirty, next) = term.graphics_mut().tick(start);
        assert!(dirty);
        assert_eq!(next, Some(start + Duration::from_millis(5)));
        {
            let cache = term.graphics().surface_cache.borrow();
            assert!(cache.entries.is_empty());
            assert_eq!(cache.bytes, 0);
        }
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 0, 0), 0xff00_ff00);
        assert!(
            term.graphics()
                .surface_cache
                .borrow()
                .entries
                .contains_key(&42)
        );

        term.feed(b"\x1b_Ga=f,i=42,r=2,s=1,v=1,f=24;AAD/\x1b\\");
        assert!(term.graphics().surface_cache.borrow().entries.is_empty());
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 0, 0), 0xff00_00ff);
        assert!(
            term.graphics()
                .surface_cache
                .borrow()
                .entries
                .contains_key(&42)
        );

        term.feed(b"\x1b_Ga=f,i=42,s=1,v=1,f=24;/wAA\x1b\\");
        assert!(term.graphics().surface_cache.borrow().entries.is_empty());
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 0, 0), 0xff00_00ff);

        term.feed(b"\x1b_Ga=c,i=42,r=3,c=2,x=0,y=0,w=1,h=1,C=1\x1b\\");
        assert!(term.graphics().surface_cache.borrow().entries.is_empty());
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 0, 0), 0xffff_0000);

        term.feed(b"\x1b_Ga=d,d=F,i=42,r=3\x1b\\");
        assert!(term.graphics().surface_cache.borrow().entries.is_empty());
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 0, 0), 0xffff_0000);

        term.feed(b"\x1b_Ga=a,i=42,c=1\x1b\\");
        assert!(term.graphics().surface_cache.borrow().entries.is_empty());
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 0, 0), 0xffff_0000);
        assert!(
            term.graphics()
                .surface_cache
                .borrow()
                .entries
                .contains_key(&42)
        );
    }

    #[test]
    fn surface_cache_respects_small_limits_and_oversized_entries() {
        use pangocairo::cairo::Format;

        fn surface(width: i32, height: i32) -> ImageSurface {
            ImageSurface::create(Format::ARgb32, width, height).unwrap()
        }

        let mut cache = SurfaceCache::new(64, 2);
        assert!(cache.insert(1, surface(2, 2)).is_some());
        assert!(cache.insert(2, surface(2, 2)).is_some());
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.bytes, 32);

        let clock = cache.clock;
        assert!(cache.get(1).is_some());
        assert_eq!(cache.clock, clock + 1);
        assert_eq!(cache.entries.get(&1).unwrap().last_used, cache.clock);
        assert!(cache.insert(3, surface(2, 2)).is_some());
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.entries.contains_key(&1));
        assert!(!cache.entries.contains_key(&2));
        assert!(cache.entries.contains_key(&3));
        assert_eq!(cache.bytes, 32);

        assert!(cache.insert(4, surface(8, 8)).is_none());
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.bytes, 32);
        assert!(cache.entries.contains_key(&1));
        assert!(cache.entries.contains_key(&3));
        assert!(cache.get(4).is_none());

        let mut bytes_cache = SurfaceCache::new(64, 8);
        assert!(bytes_cache.insert(1, surface(4, 2)).is_some());
        assert!(bytes_cache.insert(2, surface(4, 2)).is_some());
        assert_eq!(bytes_cache.bytes, 64);
        assert!(bytes_cache.insert(3, surface(2, 2)).is_some());
        assert!(!bytes_cache.entries.contains_key(&1));
        assert!(bytes_cache.entries.contains_key(&2));
        assert!(bytes_cache.entries.contains_key(&3));
        assert!(bytes_cache.bytes <= bytes_cache.budget);
        assert!(cache.fits(64));
        assert!(!cache.fits(65));
    }

    #[test]
    fn paint_oversized_image_uses_transient_cache_and_preserves_normal_cache() {
        use base64::Engine as _;
        use pangocairo::cairo::Format;

        let size = window(3, 1);
        let width = i32::from(size.num_cols) * i32::from(size.cell_width);
        let height = i32::from(size.num_lines) * i32::from(size.cell_height);
        let mut term = Terminal::new(size);
        term.feed(b"\x1b_Ga=T,i=1,s=1,v=1,f=24,c=1,r=1,C=1;/wAA\x1b\\");
        term.graphics_mut().surface_cache.get_mut().budget = 32;
        let colors: Colors = [None; 259];
        let mut replies = Vec::new();
        let payload = base64::engine::general_purpose::STANDARD.encode([0u8; 4 * 4 * 3]);
        let command = format!("a=T,i=2,s=4,v=4,f=24,c=1,r=1,C=1;{payload}");
        term.graphics_mut().execute(
            command.as_bytes(),
            (1, 0),
            size,
            &colors,
            &mut replies,
            None,
        );
        term.graphics_mut().execute(
            b"a=p,i=2,q=1,C=1,c=1,r=1",
            (2, 0),
            size,
            &colors,
            &mut replies,
            None,
        );
        let mut surface = ImageSurface::create(Format::ARgb32, width, height).unwrap();
        paint_layer(&term, &mut surface, Layer::AboveText);
        assert_eq!(pixel_at(&mut surface, 0, 0), 0xffff_0000);
        assert_eq!(pixel_at(&mut surface, 8, 0), 0xff00_0000);
        assert_eq!(pixel_at(&mut surface, 16, 0), 0xff00_0000);
        {
            let cache = term.graphics().surface_cache.borrow();
            assert_eq!(cache.entries.len(), 1);
            assert!(cache.entries.contains_key(&1));
            assert!(!cache.entries.contains_key(&2));
            assert!(cache.bytes <= cache.budget);
        }
        paint_layer(&term, &mut surface, Layer::AboveText);
        {
            let cache = term.graphics().surface_cache.borrow();
            assert_eq!(cache.entries.len(), 1);
            assert!(cache.entries.contains_key(&1));
        }
    }

    #[test]
    fn resource_limits_for_images_and_placements() {
        let size = window(10, 4);
        let mut graphics = Graphics::default();
        let mut replies = Vec::new();
        for number in 1..=MAX_IMAGES + 1 {
            let command = format!("a=t,i={number},q=1,s=1,v=1,f=24;AAAA");
            run(
                &mut graphics,
                command.as_bytes(),
                (0, 0),
                size,
                &mut replies,
            );
        }
        assert_eq!(graphics.images.len(), MAX_IMAGES);
        assert!(!graphics.images.contains_key(&1));
        assert!(graphics.images.contains_key(&(MAX_IMAGES as u64 + 1)));

        let mut placements = Graphics::default();
        run(
            &mut placements,
            b"a=t,i=1,q=1,s=1,v=1,f=24;AAAA",
            (0, 0),
            size,
            &mut replies,
        );
        for _ in 0..MAX_PLACEMENTS {
            run(&mut placements, b"a=p,i=1,q=1", (0, 0), size, &mut replies);
        }
        assert_eq!(placements.placements.len(), MAX_PLACEMENTS);
        replies.clear();
        run(&mut placements, b"a=p,i=1,q=1", (0, 0), size, &mut replies);
        assert!(text(&replies).contains("ENOSPC:"));
        assert_eq!(placements.placements.len(), MAX_PLACEMENTS);
    }

    #[test]
    fn revision_changes_on_visible_mutations() {
        let size = window(4, 2);
        let mut graphics = Graphics::default();
        assert_eq!(graphics.revision(), 0);
        let mut replies = Vec::new();
        run(&mut graphics, RED, (0, 0), size, &mut replies);
        let executed = graphics.revision();
        assert_ne!(executed, 0);
        run(&mut graphics, b"a=p,i=42,q=1", (0, 0), size, &mut replies);
        let placed = graphics.revision();
        assert_ne!(placed, executed);
        graphics.scroll(0, 2, 1, true, 0, size);
        let scrolled = graphics.revision();
        assert_ne!(scrolled, placed);
        graphics.recolor(&COLORS);
        let recolored = graphics.revision();
        assert_ne!(recolored, scrolled);
        graphics.clear_visible(size, None);
        let cleared = graphics.revision();
        assert_ne!(cleared, recolored);
        assert!(graphics.is_empty());
        assert_eq!(Graphics::default().revision(), 0);
    }
}
