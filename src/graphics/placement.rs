//! Placement geometry, clipping and Cairo drawing.

use std::error::Error as StdError;
use std::io;

use pangocairo::cairo::{Antialias, Context, Extend, Format, ImageSurface};

use super::Error;
use super::command::Command;
use super::pixels::Raster;
use crate::model::WindowSize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    BelowBackground,
    BelowText,
    AboveText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Point {
    pub(crate) x: i64,
    pub(crate) y: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CellSize {
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl CellSize {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width: width.max(1),
            height: height.max(1),
        }
    }

    pub(crate) fn from_window(size: WindowSize) -> Self {
        Self::new(u32::from(size.cell_width), u32::from(size.cell_height))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Geometry {
    pub(crate) cols: u32,
    pub(crate) rows: u32,
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rect {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct Placement {
    pub(crate) uid: u64,
    pub(crate) image: u64,
    pub(crate) id: u32,
    pub(crate) parent: Option<u64>,
    pub(crate) virtual_: bool,
    /// For a relative placement this is an offset; for an absolute placement
    /// it is the cell position on the live screen.
    pub(crate) position: Option<Point>,
    pub(crate) source: Rect,
    pub(crate) cols: u32,
    pub(crate) rows: u32,
    pub(crate) offset_x: u32,
    pub(crate) offset_y: u32,
    pub(crate) z: i32,
    pub(crate) clip_top: u32,
    pub(crate) clip_bottom: u32,
    pub(crate) removed: bool,
}

fn extent(pixels: f64, cell: u32) -> u32 {
    let value = (pixels / f64::from(cell.max(1))).ceil();
    if !value.is_finite() || value <= 0.0 {
        0
    } else if value >= 65536.0 {
        65536
    } else {
        value as u32
    }
}

fn invalid_data(message: &'static str) -> Box<dyn StdError> {
    Box::new(io::Error::new(io::ErrorKind::InvalidData, message))
}

/// Convert a native premultiplied-ARGB raster into a Cairo image surface.
pub(crate) fn image_surface(raster: &Raster) -> Result<ImageSurface, Box<dyn StdError>> {
    if raster.width == 0 || raster.height == 0 {
        return Err(invalid_data("image dimensions must be positive"));
    }
    let width = i32::try_from(raster.width).map_err(|_| invalid_data("image too wide"))?;
    let height = i32::try_from(raster.height).map_err(|_| invalid_data("image too tall"))?;
    let raster_width =
        usize::try_from(raster.width).map_err(|_| invalid_data("invalid image width"))?;
    let raster_height =
        usize::try_from(raster.height).map_err(|_| invalid_data("invalid image height"))?;
    let count = raster_width
        .checked_mul(raster_height)
        .ok_or_else(|| invalid_data("image pixel count overflow"))?;
    if raster.pixels.len() < count {
        return Err(invalid_data("image pixel data is short"));
    }
    let mut surface = ImageSurface::create(Format::ARgb32, width, height)?;
    let stride = usize::try_from(surface.stride()).map_err(|_| invalid_data("invalid stride"))?;
    let row_bytes = raster_width
        .checked_mul(4)
        .ok_or_else(|| invalid_data("image row overflow"))?;
    let surface_len = stride
        .checked_mul(raster_height)
        .ok_or_else(|| invalid_data("image surface overflow"))?;
    if stride < row_bytes {
        return Err(invalid_data("invalid image surface stride"));
    }
    {
        let mut data = surface.data()?;
        if data.len() < surface_len {
            return Err(invalid_data("image surface data is short"));
        }
        for row in 0..raster_height {
            let source_start = row * raster_width;
            let dest_start = row * stride;
            for column in 0..raster_width {
                let pixel = raster.pixels[source_start + column];
                let offset = dest_start + column * 4;
                data[offset..offset + 4].copy_from_slice(&pixel.to_ne_bytes());
            }
        }
    }
    surface.flush();
    Ok(surface)
}

impl Placement {
    pub(crate) fn init(
        uid: u64,
        image: u64,
        command: &Command,
        raster: &Raster,
        cursor: Point,
        cell: CellSize,
    ) -> Result<Placement, Error> {
        let cell = CellSize::new(cell.width, cell.height);
        if command.u_flag > 1
            || command.c_flag > 1
            || command.x_offset >= cell.width
            || command.y_offset >= cell.height
            || command.x >= raster.width
            || command.y >= raster.height
            || (command.u_flag == 1 && command.parent != 0)
            || (command.parent_id != 0 && command.parent == 0)
            || command.c > 65535
            || command.r > 65535
        {
            return Err(Error::Malformed);
        }
        let width = raster.width - command.x;
        let height = raster.height - command.y;
        let placement = Placement {
            uid,
            image,
            id: if image <= u64::from(u32::MAX) {
                command.p
            } else {
                0
            },
            parent: None,
            virtual_: command.u_flag == 1,
            position: if command.u_flag == 1 {
                None
            } else if command.parent != 0 {
                Some(Point {
                    x: i64::from(command.h_offset),
                    y: i64::from(command.v_offset),
                })
            } else {
                Some(cursor)
            },
            source: Rect {
                x: command.x,
                y: command.y,
                width: if command.w == 0 {
                    width
                } else {
                    width.min(command.w)
                },
                height: if command.h == 0 {
                    height
                } else {
                    height.min(command.h)
                },
            },
            cols: command.c,
            rows: command.r,
            offset_x: command.x_offset,
            offset_y: command.y_offset,
            z: command.z,
            clip_top: 0,
            clip_bottom: 0,
            removed: false,
        };
        let geometry = placement.geometry(cell);
        if geometry.cols > 65535 || geometry.rows > 65535 {
            return Err(Error::TooLarge);
        }
        Ok(placement)
    }

    pub(crate) fn layer(&self) -> Layer {
        if self.z < -1_073_741_824 {
            Layer::BelowBackground
        } else if self.z < 0 {
            Layer::BelowText
        } else {
            Layer::AboveText
        }
    }

    pub(crate) fn less_than(&self, other: &Placement) -> bool {
        if self.z != other.z {
            return self.z < other.z;
        }
        let left = self.image as u32;
        let right = other.image as u32;
        if left != right {
            return left < right;
        }
        self.uid < other.uid
    }

    /// An explicit cell rectangle is the destination for a normal placement.
    /// Letterboxing each crop separately exposes the background between tiles
    /// when an image's pixel dimensions aren't multiples of the cell size.
    pub(crate) fn geometry(&self, cell: CellSize) -> Geometry {
        let cell = CellSize::new(cell.width, cell.height);
        let x = f64::from(self.offset_x.min(cell.width - 1));
        let y = f64::from(self.offset_y.min(cell.height - 1));
        let width = f64::from(self.source.width);
        let height = f64::from(self.source.height);
        let box_width = f64::from(self.cols) * f64::from(cell.width) - x;
        let box_height = f64::from(self.rows) * f64::from(cell.height) - y;
        if self.cols != 0 && self.rows != 0 && !self.virtual_ {
            return Geometry {
                cols: self.cols,
                rows: self.rows,
                x,
                y,
                width: box_width,
                height: box_height,
            };
        }
        // Unicode placeholder grids and one-dimensional requests retain the
        // source aspect ratio. An implicit rectangle uses the native pixel size.
        let scale = if self.cols != 0 && self.rows != 0 {
            (box_width / width).min(box_height / height)
        } else if self.cols != 0 {
            box_width / width
        } else if self.rows != 0 {
            box_height / height
        } else {
            1.0
        };
        let scaled_width = width * scale;
        let scaled_height = height * scale;
        Geometry {
            cols: if self.cols != 0 {
                self.cols
            } else {
                extent(scaled_width + x, cell.width)
            },
            rows: if self.rows != 0 {
                self.rows
            } else {
                extent(scaled_height + y, cell.height)
            },
            x: x + ((box_width - scaled_width) / 2.0).max(0.0),
            y: y + ((box_height - scaled_height) / 2.0).max(0.0),
            width: scaled_width,
            height: scaled_height,
        }
    }

    pub(crate) fn draw(
        &self,
        cr: &Context,
        surface: &ImageSurface,
        point: Point,
        cell: CellSize,
        geometry: &Geometry,
    ) -> Result<(), Box<dyn StdError>> {
        let cell = CellSize::new(cell.width, cell.height);
        let source = self.source;
        let surface_width =
            u32::try_from(surface.width()).map_err(|_| invalid_data("invalid image surface"))?;
        let surface_height =
            u32::try_from(surface.height()).map_err(|_| invalid_data("invalid image surface"))?;
        if source.width == 0
            || source.height == 0
            || source
                .x
                .checked_add(source.width)
                .is_none_or(|end| end > surface_width)
            || source
                .y
                .checked_add(source.height)
                .is_none_or(|end| end > surface_height)
        {
            return Err(invalid_data("image source rectangle out of bounds"));
        }

        let cell_width = f64::from(cell.width);
        let cell_height = f64::from(cell.height);
        let x = point.x as f64 * cell_width;
        let y = point.y as f64 * cell_height;
        cr.save()?;
        let result = (|| -> Result<(), Box<dyn StdError>> {
            cr.set_antialias(Antialias::None);
            if self.clip_top != 0 || self.clip_bottom != 0 {
                let rows = geometry
                    .rows
                    .saturating_sub(self.clip_top)
                    .saturating_sub(self.clip_bottom);
                cr.rectangle(
                    x,
                    y + f64::from(self.clip_top) * cell_height,
                    f64::from(geometry.cols) * cell_width,
                    f64::from(rows) * cell_height,
                );
                cr.clip();
            }
            cr.translate(x + geometry.x, y + geometry.y);
            cr.scale(
                geometry.width / f64::from(source.width),
                geometry.height / f64::from(source.height),
            );
            cr.rectangle(0.0, 0.0, f64::from(source.width), f64::from(source.height));
            cr.set_source_surface(surface, -f64::from(source.x), -f64::from(source.y))?;
            cr.source().set_extend(Extend::Pad);
            cr.fill()?;
            Ok(())
        })();
        let restore = cr.restore();
        result?;
        restore?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raster(width: u32, height: u32) -> Raster {
        Raster {
            width,
            height,
            pixels: vec![0; (width * height) as usize],
            indices: None,
        }
    }

    #[test]
    fn explicit_placements_fill_cells_and_virtual_preserves_aspect() {
        let cell = CellSize::new(10, 20);
        let image = raster(90, 40);
        let command = Command {
            a: b'T',
            x: 10,
            w: 100,
            c: 4,
            r: 4,
            ..Command::default()
        };
        let mut placement =
            Placement::init(1, 9, &command, &image, Point::default(), cell).unwrap();
        let full = placement.geometry(cell);
        assert_eq!((full.width, full.height, full.y), (40.0, 80.0, 0.0));
        placement.virtual_ = true;
        let geometry = placement.geometry(cell);
        assert_eq!(
            (geometry.width, geometry.height, geometry.y),
            (40.0, 20.0, 30.0)
        );
        placement.cols = 0;
        assert_eq!(placement.geometry(cell).cols, 16);
    }

    #[test]
    fn adjacent_translucent_crops_cover_every_destination_pixel_exactly_once() {
        let cell = CellSize::new(10, 23);
        let pixels = vec![0x8040_2010u32; 19 * 45];
        let image = Raster {
            width: 19,
            height: 45,
            pixels,
            indices: None,
        };
        let source_surface = image_surface(&image).unwrap();
        let mut surface = ImageSurface::create(Format::ARgb32, 20, 46).unwrap();
        let stride;
        {
            let mut data = surface.data().unwrap();
            stride = data.len() / 46;
            data.fill(0);
        }
        let cr = Context::new(&surface).unwrap();
        for row in 0..2u32 {
            for col in 0..2u32 {
                let pos = Point {
                    x: i64::from(col),
                    y: i64::from(row),
                };
                let command = Command {
                    x: col * 10,
                    y: row * 22,
                    w: if col == 0 { 10 } else { 9 },
                    h: if row == 0 { 22 } else { 23 },
                    c: 1,
                    r: 1,
                    ..Command::default()
                };
                let placement = Placement::init(1, 9, &command, &image, pos, cell).unwrap();
                let geometry = placement.geometry(cell);
                placement
                    .draw(&cr, &source_surface, pos, cell, &geometry)
                    .unwrap();
            }
        }
        drop(cr);
        surface.flush();
        let data = surface.data().unwrap();
        assert_eq!(stride, 80);
        for row in 0..46usize {
            for col in 0..20usize {
                let offset = row * stride + col * 4;
                let pixel = u32::from_ne_bytes(data[offset..offset + 4].try_into().unwrap());
                assert_eq!(pixel, 0x8040_2010, "pixel at {col},{row}");
            }
        }
    }

    #[test]
    fn z_order_layers_and_tie_breakers() {
        let cell = CellSize::new(8, 16);
        let image = raster(1, 1);
        let command = Command {
            c: 1,
            r: 1,
            ..Command::default()
        };
        let mut first = Placement::init(1, 9, &command, &image, Point::default(), cell).unwrap();
        first.z = -2;
        assert_eq!(first.layer(), Layer::BelowText);
        first.z = -1_073_741_824;
        assert_eq!(first.layer(), Layer::BelowText);
        first.z = -1_073_741_825;
        assert_eq!(first.layer(), Layer::BelowBackground);
        first.z = 0;
        assert_eq!(first.layer(), Layer::AboveText);
        let second = Placement::init(2, 9, &command, &image, Point::default(), cell).unwrap();
        assert!(first.less_than(&second));

        let bad = Command {
            u_flag: 1,
            parent: 1,
            ..Command::default()
        };
        assert_eq!(
            Placement::init(3, 9, &bad, &image, Point::default(), cell).unwrap_err(),
            Error::Malformed
        );
        let bad = Command {
            x: 1,
            ..Command::default()
        };
        assert_eq!(
            Placement::init(3, 9, &bad, &image, Point::default(), cell).unwrap_err(),
            Error::Malformed
        );
    }
}
