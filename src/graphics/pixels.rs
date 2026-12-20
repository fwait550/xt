//! Bounded Kitty graphics pixel decoding.
//!
//! Mirrors `zoot/src/pixels.zig`: decodes raw RGB/RGBA and indexed pixels,
//! standard zlib streams, and PNG images into premultiplied ARGB rasters.
//! Local file, temporary file, and POSIX shared memory media are pinned and
//! validated before reading, are never mmapped, and are removed only when the
//! original inode still matches in a trusted temporary directory.

use std::io::Cursor;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;

use flate2::{Decompress, FlushDecompress, Status};
use rustix::fd::OwnedFd;
use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, ResolveFlags, Stat, fstat, fstatfs, openat2, statat,
    unlinkat,
};
use rustix::io::{Errno, pread};
use rustix::process::geteuid;
use rustix::shm;

use crate::model::{Color, Colors};
use crate::palette;

pub(super) const MAX_BYTES: usize = 128 * 1024 * 1024;

const PATH_MAX: usize = 4096;
const NAME_MAX: usize = 255;
const S_ISVTX: u32 = 0o1000;

// Linux filesystem magic values accepted for ordinary local files.
const TMPFS_MAGIC: u32 = 0x0102_1994;
const RAMFS_MAGIC: u32 = 0x8584_58f6;
const EXT4_SUPER_MAGIC: u32 = 0x0000_ef53;
const BTRFS_SUPER_MAGIC: u32 = 0x9123_683e;
const XFS_SUPER_MAGIC: u32 = 0x5846_5342;
const OVERLAYFS_SUPER_MAGIC: u32 = 0x794c_7630;
const F2FS_SUPER_MAGIC: u32 = 0xf2f5_2010;
const MSDOS_SUPER_MAGIC: u32 = 0x0000_4d44;
const EXFAT_SUPER_MAGIC: u32 = 0x2011_bab0;
const SQUASHFS_MAGIC: u32 = 0x7371_7368;
const FUSE_SUPER_MAGIC: u32 = 0x6573_5546;
const NFS_SUPER_MAGIC: u32 = 0x0000_6969;
const CIFS_MAGIC_NUMBER: u32 = 0xff53_4d42;
const SMB2_MAGIC_NUMBER: u32 = 0xfe53_4d42;
const ECRYPTFS_SUPER_MAGIC: u32 = 0x0000_f15f;
const EROFS_SUPER_MAGIC_V1: u32 = 0xe0f5_e1e2;
const V9FS_MAGIC: u32 = 0x0102_1997;
const ZFS_SUPER_MAGIC: u32 = 0x2fc1_2fc1;
const BCACHEFS_SUPER_MAGIC: u32 = 0xca45_1a4e;
const NTFS_SUPER_MAGIC: u32 = 0x5346_544e;

/// Kitty graphics source descriptor with zoot's command defaults.
#[derive(Clone, Copy, Debug)]
pub(super) struct Source {
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub medium: u8,
    pub compressed: bool,
    pub size: u32,
    pub offset: u32,
}

impl Default for Source {
    fn default() -> Self {
        Self {
            format: 32,
            width: 0,
            height: 0,
            medium: b'd',
            compressed: false,
            size: 0,
            offset: 0,
        }
    }
}

/// Native premultiplied ARGB raster.
#[derive(Clone, Debug)]
pub(super) struct Raster {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
    /// Alpha is preserved in pixels, even when a palette color is black.
    pub indices: Option<Vec<u8>>,
}

impl Raster {
    fn init(width: u32, height: u32, indexed: bool) -> Result<Self, DecodeError> {
        let count = pixel_count(width, height, indexed)?;
        let pixels = try_vec(count, 0u32)?;
        let indices = if indexed {
            Some(try_vec(count, 0u8)?)
        } else {
            None
        };
        Ok(Self {
            width,
            height,
            pixels,
            indices,
        })
    }

    pub(super) fn bytes(&self) -> usize {
        self.pixels.len() * std::mem::size_of::<u32>() + self.indices.as_ref().map_or(0, Vec::len)
    }

    pub(super) fn recolor(&mut self, colors: &Colors) {
        let Some(indices) = self.indices.as_deref() else {
            return;
        };
        for (pixel, &index) in self.pixels.iter_mut().zip(indices) {
            let alpha = (*pixel >> 24) as u8;
            let color = palette::resolve(Color::Indexed(index), colors);
            *pixel = indexed_pixel(color, alpha);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeError {
    InvalidData,
    Unsupported,
    TooLarge,
    BadFile,
    OutOfMemory,
}

impl DecodeError {
    fn message(self, source: Source) -> &'static str {
        match self {
            Self::BadFile => "EBADF:Failed to read image file",
            Self::Unsupported => "EINVAL:Unsupported image encoding",
            Self::InvalidData => {
                if source.format == 100 && !source.compressed {
                    "EBADPNG:Invalid PNG data"
                } else if source.width != 0 && source.height != 0 && !source.compressed {
                    "ENODATA:Incorrect amount of pixel data"
                } else {
                    "EINVAL:Invalid image data"
                }
            }
            Self::TooLarge => "EFBIG:Image too large",
            Self::OutOfMemory => "EINVAL:Invalid graphics command or data",
        }
    }
}

fn try_vec<T: Clone>(len: usize, value: T) -> Result<Vec<T>, DecodeError> {
    let mut vec = Vec::new();
    vec.try_reserve_exact(len)
        .map_err(|_| DecodeError::OutOfMemory)?;
    vec.resize(len, value);
    Ok(vec)
}

fn pixel_count(width: u32, height: u32, indexed: bool) -> Result<usize, DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::InvalidData);
    }
    // Cairo's image backend requires both dimensions to fit a signed 16-bit value.
    if width > 32767 || height > 32767 {
        return Err(DecodeError::TooLarge);
    }
    let count =
        usize::try_from(u64::from(width) * u64::from(height)).map_err(|_| DecodeError::TooLarge)?;
    let storage: usize = if indexed { 5 } else { 4 };
    if count > MAX_BYTES / storage {
        return Err(DecodeError::TooLarge);
    }
    Ok(count)
}

fn scale(channel: u8, alpha: u8) -> u32 {
    (u32::from(channel) * u32::from(alpha) + 127) / 255
}

pub(super) fn premultiply(r: u8, g: u8, b: u8, a: u8) -> u32 {
    (u32::from(a) << 24) | (scale(r, a) << 16) | (scale(g, a) << 8) | scale(b, a)
}

fn indexed_pixel(color: u32, alpha: u8) -> u32 {
    premultiply((color >> 16) as u8, (color >> 8) as u8, color as u8, alpha)
}

pub(super) fn decode(source: Source, data: &[u8], colors: &Colors) -> Result<Raster, &'static str> {
    decode_inner(source, data, colors).map_err(|error| error.message(source))
}

fn decode_inner(source: Source, data: &[u8], colors: &Colors) -> Result<Raster, DecodeError> {
    let raw_len = match source.format {
        8 | 16 | 24 | 32 => {
            let indexed = source.format <= 16;
            let count = pixel_count(source.width, source.height, indexed)?;
            count
                .checked_mul((source.format / 8) as usize)
                .ok_or(DecodeError::TooLarge)?
        }
        100 => {
            if source.compressed && source.size == 0 {
                return Err(DecodeError::InvalidData);
            }
            0
        }
        _ => return Err(DecodeError::Unsupported),
    };
    match source.medium {
        b'd' => {
            if data.len() > MAX_BYTES || u64::from(source.size) > MAX_BYTES as u64 {
                return Err(DecodeError::TooLarge);
            }
            decode_input(source, raw_len, data, colors, false)
        }
        b'f' | b't' | b's' => {
            // No distinct failure responses for missing, forbidden, short or malformed local files.
            decode_file(source, raw_len, data, colors).map_err(|_| DecodeError::BadFile)
        }
        _ => Err(DecodeError::Unsupported),
    }
}

fn decode_input(
    source: Source,
    raw_len: usize,
    data: &[u8],
    colors: &Colors,
    from_file: bool,
) -> Result<Raster, DecodeError> {
    if data.is_empty() || (!source.compressed && raw_len != 0 && data.len() != raw_len) {
        return Err(DecodeError::InvalidData);
    }
    if raw_len != 0 {
        let indexed = source.format <= 16;
        let mut raster = Raster::init(source.width, source.height, indexed)?;
        let stride = (source.format / 8) as usize;
        if source.compressed {
            let inflated = inflate_exact(data, raw_len)?;
            convert(&mut raster, &inflated, stride, colors);
        } else {
            convert(&mut raster, data, stride, colors);
        }
        return Ok(raster);
    }
    if !source.compressed {
        return decode_png(data);
    }
    // Direct PNG transfers declare the expanded PNG length in S. For files, S
    // selects the compressed byte range, so the expanded length is unknown.
    if !from_file {
        let expected = usize::try_from(source.size).map_err(|_| DecodeError::TooLarge)?;
        let inflated = inflate_exact(data, expected)?;
        decode_png(&inflated)
    } else {
        let inflated = inflate_png_file(data)?;
        decode_png(&inflated)
    }
}

fn convert(raster: &mut Raster, data: &[u8], stride: usize, colors: &Colors) {
    debug_assert_eq!(data.len(), raster.pixels.len() * stride);
    if let Some(indices) = raster.indices.as_mut() {
        for ((pixel, index), bytes) in raster
            .pixels
            .iter_mut()
            .zip(indices.iter_mut())
            .zip(data.chunks_exact(stride))
        {
            *index = bytes[0];
            let alpha = if stride == 2 { bytes[1] } else { 255 };
            let color = palette::resolve(Color::Indexed(bytes[0]), colors);
            *pixel = indexed_pixel(color, alpha);
        }
    } else {
        for (pixel, bytes) in raster.pixels.iter_mut().zip(data.chunks_exact(stride)) {
            let alpha = if stride == 4 { bytes[3] } else { 255 };
            *pixel = premultiply(bytes[0], bytes[1], bytes[2], alpha);
        }
    }
}

fn inflate_exact(data: &[u8], len: usize) -> Result<Vec<u8>, DecodeError> {
    let mut dest = try_vec(len, 0u8)?;
    let mut stream = Decompress::new(true);
    let status = stream
        .decompress(data, &mut dest, FlushDecompress::Finish)
        .map_err(|_| DecodeError::InvalidData)?;
    if !matches!(status, Status::StreamEnd)
        || stream.total_in() != data.len() as u64
        || stream.total_out() != len as u64
    {
        return Err(DecodeError::InvalidData);
    }
    Ok(dest)
}

fn push_bounded(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), DecodeError> {
    let new_len = out
        .len()
        .checked_add(bytes.len())
        .ok_or(DecodeError::TooLarge)?;
    if new_len > MAX_BYTES {
        return Err(DecodeError::TooLarge);
    }
    if out.capacity() < new_len {
        let grown = out.capacity().saturating_mul(2).clamp(4096, MAX_BYTES);
        let target = new_len.max(grown);
        out.try_reserve_exact(target - out.len())
            .map_err(|_| DecodeError::OutOfMemory)?;
    }
    out.extend_from_slice(bytes);
    Ok(())
}

fn inflate_png_file(data: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let mut stream = Decompress::new(true);
    let mut out = Vec::new();
    let mut chunk = try_vec(64 * 1024, 0u8)?;
    let mut consumed = 0usize;
    loop {
        if out.len() == MAX_BYTES {
            return Err(DecodeError::TooLarge);
        }
        let before_in = stream.total_in();
        let before_out = stream.total_out();
        let status = stream
            .decompress(&data[consumed..], &mut chunk, FlushDecompress::None)
            .map_err(|_| DecodeError::InvalidData)?;
        let now_in = usize::try_from(stream.total_in()).map_err(|_| DecodeError::InvalidData)?;
        let produced = usize::try_from(stream.total_out() - before_out)
            .map_err(|_| DecodeError::InvalidData)?;
        if now_in < consumed || now_in > data.len() || produced > chunk.len() {
            return Err(DecodeError::InvalidData);
        }
        consumed = now_in;
        push_bounded(&mut out, &chunk[..produced])?;
        match status {
            Status::StreamEnd => {
                if consumed == data.len() {
                    return Ok(out);
                }
                return Err(DecodeError::InvalidData);
            }
            Status::Ok => {
                if produced != chunk.len() {
                    return Err(DecodeError::InvalidData);
                }
            }
            Status::BufError => return Err(DecodeError::InvalidData),
        }
        if stream.total_in() == before_in && produced == 0 {
            return Err(DecodeError::InvalidData);
        }
    }
}

fn decode_png(data: &[u8]) -> Result<Raster, DecodeError> {
    let mut options = png::DecodeOptions::default();
    options.set_ignore_adler32(false);
    options.set_ignore_crc(false);
    let mut decoder = png::Decoder::new_with_options(Cursor::new(data), options);
    decoder.set_limits(png::Limits { bytes: MAX_BYTES });
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let header = decoder
        .read_header_info()
        .map_err(|_| DecodeError::InvalidData)?;
    let (width, height) = header.size();
    let count = pixel_count(width, height, false)?;
    let mut reader = decoder.read_info().map_err(|_| DecodeError::InvalidData)?;
    if reader.info().size() != (width, height) {
        return Err(DecodeError::InvalidData);
    }
    let (color_type, bit_depth) = reader.output_color_type();
    if !matches!(bit_depth, png::BitDepth::Eight) {
        return Err(DecodeError::InvalidData);
    }
    let stride = match color_type {
        png::ColorType::Rgba => 4usize,
        png::ColorType::GrayscaleAlpha => 2usize,
        _ => return Err(DecodeError::InvalidData),
    };
    let buffer_size = count.checked_mul(stride).ok_or(DecodeError::TooLarge)?;
    if reader.output_buffer_size() != Some(buffer_size) {
        return Err(DecodeError::InvalidData);
    }
    if !reader.info().interlaced {
        let mut raster = Raster::init(width, height, false)?;
        let mut rows = 0usize;
        while let Some(row) = reader.next_row().map_err(|_| DecodeError::InvalidData)? {
            if rows >= height as usize {
                return Err(DecodeError::InvalidData);
            }
            let bytes = row.data();
            if bytes.len() != width as usize * stride {
                return Err(DecodeError::InvalidData);
            }
            let start = rows * width as usize;
            convert_png_pixels(
                &mut raster.pixels[start..start + width as usize],
                bytes,
                stride,
            );
            rows += 1;
        }
        if rows != height as usize {
            return Err(DecodeError::InvalidData);
        }
        reader.finish().map_err(|_| DecodeError::InvalidData)?;
        return Ok(raster);
    }
    let mut raw = try_vec(buffer_size, 0u8)?;
    let output = reader
        .next_frame(&mut raw)
        .map_err(|_| DecodeError::InvalidData)?;
    if output.width != width
        || output.height != height
        || output.line_size != width as usize * stride
        || output.color_type != color_type
        || !matches!(output.bit_depth, png::BitDepth::Eight)
    {
        return Err(DecodeError::InvalidData);
    }
    reader.finish().map_err(|_| DecodeError::InvalidData)?;
    let mut raster = Raster::init(width, height, false)?;
    convert_png_pixels(&mut raster.pixels, &raw, stride);
    Ok(raster)
}

fn convert_png_pixels(pixels: &mut [u32], bytes: &[u8], stride: usize) {
    if stride == 4 {
        let (pixel_bytes, rest) = bytes.as_chunks::<4>();
        debug_assert!(rest.is_empty());
        for (pixel, p) in pixels.iter_mut().zip(pixel_bytes) {
            *pixel = premultiply(p[0], p[1], p[2], p[3]);
        }
    } else {
        let (pixel_bytes, rest) = bytes.as_chunks::<2>();
        debug_assert!(rest.is_empty());
        for (pixel, p) in pixels.iter_mut().zip(pixel_bytes) {
            *pixel = premultiply(p[0], p[0], p[0], p[1]);
        }
    }
}

fn decode_file(
    source: Source,
    raw_len: usize,
    name: &[u8],
    colors: &Colors,
) -> Result<Raster, DecodeError> {
    if name.is_empty() || name.len() >= PATH_MAX || name.contains(&0) {
        return Err(DecodeError::BadFile);
    }
    let shm = source.medium == b's';
    let pinned = if shm {
        let leaf = shm_leaf(name)?;
        let mut path = [0u8; 9 + NAME_MAX];
        path[..9].copy_from_slice(b"/dev/shm/");
        path[9..9 + leaf.len()].copy_from_slice(leaf);
        rustix::fs::open(
            &path[..9 + leaf.len()],
            OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|_| DecodeError::BadFile)?
    } else {
        openat2(
            CWD,
            name,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(|_| DecodeError::BadFile)?
    };
    let st = fstat(&pinned).map_err(|_| DecodeError::BadFile)?;
    if !FileType::from_raw_mode(st.st_mode).is_file() || !ordinary_filesystem(&pinned, shm) {
        return Err(DecodeError::BadFile);
    }
    if shm && (st.st_uid != geteuid().as_raw() || st.st_nlink != 1) {
        return Err(DecodeError::BadFile);
    }
    let size = st.st_size;
    let offset = i64::from(source.offset);
    if size <= offset {
        return Err(DecodeError::BadFile);
    }
    let available = (size - offset) as u64;
    let len: u64 = if source.size != 0 {
        u64::from(source.size)
    } else if !source.compressed && raw_len != 0 {
        raw_len as u64
    } else {
        available
    };
    if len > available || len > MAX_BYTES as u64 {
        return Err(DecodeError::BadFile);
    }
    let len = len as usize;

    // Reopening the original path here would race a rename/symlink swap.
    let proc_path = format!("/proc/self/fd/{}", pinned.as_raw_fd());
    let fd = rustix::fs::open(
        proc_path.as_bytes(),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
    )
    .map_err(|_| DecodeError::BadFile)?;
    let mut buffer = try_vec(len, 0u8)?;
    read_exact(&fd, source.offset, &mut buffer)?;
    let result = decode_input(source, raw_len, &buffer, colors, true)?;
    if source.medium == b't' || shm {
        remove_temporary(name, &st, shm);
    }
    Ok(result)
}

fn read_exact(fd: &OwnedFd, offset: u32, dest: &mut [u8]) -> Result<(), DecodeError> {
    // A sender can truncate a file or SHM object at any time. Don't mmap it.
    let mut done = 0usize;
    while done < dest.len() {
        match pread(fd, &mut dest[done..], u64::from(offset) + done as u64) {
            Ok(0) => return Err(DecodeError::BadFile),
            Ok(got) => done += got,
            Err(Errno::INTR) => continue,
            Err(_) => return Err(DecodeError::BadFile),
        }
    }
    Ok(())
}

// Linux openat2: allow ordinary symlinks for reads but never procfs magic
// links. Cleanup requires a real directory path with no symlinks at all.
fn ordinary_filesystem(fd: &OwnedFd, shm: bool) -> bool {
    let Ok(fs) = fstatfs(fd) else {
        return false;
    };
    let f_type = fs.f_type as u32;
    if shm {
        return f_type == TMPFS_MAGIC;
    }
    // procfs/sysfs/debugfs and other kernel interfaces can present regular
    // files. Check the pinned inode's filesystem, not an untrusted pathname.
    matches!(
        f_type,
        TMPFS_MAGIC
            | RAMFS_MAGIC
            | EXT4_SUPER_MAGIC
            | BTRFS_SUPER_MAGIC
            | XFS_SUPER_MAGIC
            | OVERLAYFS_SUPER_MAGIC
            | F2FS_SUPER_MAGIC
            | MSDOS_SUPER_MAGIC
            | EXFAT_SUPER_MAGIC
            | SQUASHFS_MAGIC
            | FUSE_SUPER_MAGIC
            | NFS_SUPER_MAGIC
            | CIFS_MAGIC_NUMBER
            | SMB2_MAGIC_NUMBER
            | ECRYPTFS_SUPER_MAGIC
            | EROFS_SUPER_MAGIC_V1
            | V9FS_MAGIC
            | ZFS_SUPER_MAGIC
            | BCACHEFS_SUPER_MAGIC
            | NTFS_SUPER_MAGIC
    )
}

fn shm_leaf(name: &[u8]) -> Result<&[u8], DecodeError> {
    let leaf = if let Some(rest) = name.strip_prefix(b"/") {
        rest
    } else {
        name
    };
    if leaf.is_empty()
        || leaf.len() > NAME_MAX
        || leaf.contains(&b'/')
        || leaf == b"."
        || leaf == b".."
    {
        return Err(DecodeError::BadFile);
    }
    Ok(leaf)
}

fn trusted_directory(fd: &OwnedFd) -> bool {
    let Ok(st) = fstat(fd) else {
        return false;
    };
    if st.st_uid != 0 && st.st_uid != geteuid().as_raw() {
        return false;
    }
    st.st_mode & 0o022 == 0 || st.st_mode & S_ISVTX != 0
}

fn temporary_root_len(path: &[u8]) -> Option<usize> {
    let mut tmp = std::env::var_os("TMPDIR")
        .map(|value| value.into_vec())
        .unwrap_or_default();
    while tmp.last() == Some(&b'/') {
        tmp.pop();
    }
    let roots: [&[u8]; 4] = [b"/tmp", b"/var/tmp", b"/dev/shm", tmp.as_slice()];
    roots
        .into_iter()
        .find(|root| {
            !root.is_empty()
                && root[0] == b'/'
                && path.len() > root.len()
                && path[root.len()] == b'/'
                && path.starts_with(root)
        })
        .map(<[u8]>::len)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn remove_temporary(name: &[u8], original: &Stat, shm: bool) {
    if original.st_uid != geteuid().as_raw() || original.st_nlink != 1 {
        return;
    }
    let root_len = if shm {
        8
    } else {
        match temporary_root_len(name) {
            Some(len) => len,
            None => return,
        }
    };
    let relative: &[u8] = if shm {
        match shm_leaf(name) {
            Ok(leaf) => leaf,
            Err(_) => return,
        }
    } else {
        &name[root_len + 1..]
    };
    if !shm {
        if !contains_bytes(relative, b"tty-graphics-protocol") {
            return;
        }
        let Some(without_root) = name.strip_prefix(b"/") else {
            return;
        };
        for part in without_root.split(|&byte| byte == b'/') {
            if part.is_empty() || part == b"." || part == b".." {
                return;
            }
        }
    }
    let root: &[u8] = if shm { b"/dev/shm" } else { &name[..root_len] };
    let dir = match openat2(
        CWD,
        root,
        OFlags::PATH | OFlags::CLOEXEC | OFlags::DIRECTORY,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(dir) => dir,
        Err(_) => return,
    };
    if !trusted_directory(&dir) {
        return;
    }
    let slash = relative.iter().rposition(|&byte| byte == b'/');
    let parent = match slash {
        Some(index) => match openat2(
            &dir,
            &relative[..index],
            OFlags::PATH | OFlags::CLOEXEC | OFlags::DIRECTORY,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        ) {
            Ok(parent) => Some(parent),
            Err(_) => return,
        },
        None => None,
    };
    let parent_fd = parent.as_ref().unwrap_or(&dir);
    if parent.is_some() && !trusted_directory(parent_fd) {
        return;
    }
    let leaf = match slash {
        Some(index) => &relative[index + 1..],
        None => relative,
    };
    let current = match statat(parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(current) => current,
        Err(_) => return,
    };
    if current.st_dev != original.st_dev
        || current.st_ino != original.st_ino
        || current.st_uid != original.st_uid
        || current.st_nlink != 1
    {
        return;
    }
    if shm {
        let _ = shm::unlink(leaf);
    } else {
        let _ = unlinkat(parent_fd, leaf, AtFlags::empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use rustix::fs::mkfifoat;

    const RGBA: &[u8] = b"\xff\x64\x01\x80\x0a\x14\x1e\xff";
    const RGBA_Z: &[u8] = b"\x78\x9c\xfb\x9f\xc2\xd8\xc0\x25\x22\xf7\x1f\x00\x0e\xe1\x03\x20";
    const PNG_Z: &[u8] =
        b"\x78\x9c\xeb\x0c\xf0\x73\xe7\xe5\x92\xe2\x62\x60\x60\xe0\xf5\xf4\x70\x09\x62\x60\x60\
\x60\x62\x60\x60\x60\xe4\x60\x63\x60\x60\xf8\xa2\x54\xdf\xc5\xc0\xc0\x20\xe8\xe9\xe2\x18\
\x52\x31\x27\xf9\xc7\xfc\x43\x37\x0e\xa8\x2a\x7d\x97\x67\xe0\x7b\xc4\xac\x70\xff\xa6\xf1\
\x74\x06\x06\x06\x06\x4f\x57\x3f\x97\x75\x4e\x09\x4d\x00\x4e\x65\x13\x8d";

    static FIXTURE_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn colors() -> Colors {
        [None; 259]
    }

    fn unique_name(prefix: &str) -> String {
        let counter = FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        format!("{prefix}-{}-{counter}-{now}", std::process::id())
    }

    fn path_bytes(path: &Path) -> &[u8] {
        path.as_os_str().as_bytes()
    }

    fn write_fixture(path: &Path, data: &[u8]) {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .expect("create fixture");
        file.write_all(data).expect("write fixture");
    }

    fn encode_png(
        width: u32,
        height: u32,
        color: png::ColorType,
        depth: png::BitDepth,
        data: &[u8],
    ) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, width, height);
            encoder.set_color(color);
            encoder.set_depth(depth);
            let mut writer = encoder.write_header().expect("png header");
            writer.write_image_data(data).expect("png data");
            writer.finish().expect("png finish");
        }
        bytes
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            for _ in 0..1000 {
                let path = Path::new("/tmp").join(unique_name("xt-pixels"));
                match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => return Self { path },
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create temp directory: {error}"),
                }
            }
            panic!("could not create unique temp directory");
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn raw_rgb_rgba_zlib_and_png_premultiply_to_argb() {
        let colors = colors();
        let mut rgb = decode(
            Source {
                format: 24,
                width: 2,
                height: 1,
                ..Source::default()
            },
            b"\xff\x64\x01\x0a\x14\x1e",
            &colors,
        )
        .unwrap();
        rgb.recolor(&colors);
        assert_eq!(rgb.pixels.as_slice(), &[0xffff6401, 0xff0a141e]);
        assert!(rgb.indices.is_none());

        let png = inflate_exact(PNG_Z, 74).unwrap();
        assert_eq!(png.len(), 74);
        let sources = [
            Source {
                width: 2,
                height: 1,
                ..Source::default()
            },
            Source {
                width: 2,
                height: 1,
                compressed: true,
                ..Source::default()
            },
            Source {
                format: 100,
                ..Source::default()
            },
            Source {
                format: 100,
                compressed: true,
                size: png.len() as u32,
                ..Source::default()
            },
        ];
        let payloads: [&[u8]; 4] = [RGBA, RGBA_Z, png.as_slice(), PNG_Z];
        for (source, payload) in sources.into_iter().zip(payloads) {
            let raster = decode(source, payload, &colors).unwrap();
            assert_eq!(raster.width, 2);
            assert_eq!(raster.height, 1);
            assert_eq!(raster.pixels.as_slice(), &[0x80803201, 0xff0a141e]);
            assert_eq!(raster.bytes(), 8);
            assert!(raster.indices.is_none());
        }
    }

    #[test]
    fn indexed_images_keep_index_and_alpha_across_palette_changes() {
        let mut colors = colors();
        colors[248] = Some(0xff0000);
        colors[255] = Some(0x000000);
        let indexed = decode(
            Source {
                format: 8,
                width: 2,
                height: 1,
                ..Source::default()
            },
            b"\xf8\xff",
            &colors,
        )
        .unwrap();
        assert_eq!(indexed.pixels.as_slice(), &[0xffff0000, 0xff000000]);
        assert_eq!(indexed.indices.as_deref(), Some(b"\xf8\xff".as_slice()));
        assert_eq!(indexed.bytes(), 10);

        let mut raster = decode(
            Source {
                format: 16,
                width: 3,
                height: 1,
                ..Source::default()
            },
            b"\xff\x80\xf8\xff\xf8\x00",
            &colors,
        )
        .unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0x80000000, 0xffff0000, 0]);
        assert_eq!(raster.indices.as_deref(), Some(b"\xff\xf8\xf8".as_slice()));
        assert_eq!(raster.bytes(), 15);
        colors[255] = Some(0x00ff00);
        colors[248] = Some(0x0000ff);
        raster.recolor(&colors);
        assert_eq!(raster.pixels.as_slice(), &[0x80008000, 0xff0000ff, 0]);
        assert_eq!(raster.indices.as_deref(), Some(b"\xff\xf8\xf8".as_slice()));
    }

    #[test]
    fn invalid_dimensions_lengths_and_compression_are_rejected() {
        let colors = colors();
        assert_eq!(Source::default().format, 32);
        assert_eq!(Source::default().medium, b'd');
        assert_eq!(
            decode(Source::default(), RGBA, &colors).unwrap_err(),
            "EINVAL:Invalid image data"
        );
        assert_eq!(
            decode(
                Source {
                    width: u32::MAX,
                    height: u32::MAX,
                    ..Source::default()
                },
                RGBA,
                &colors
            )
            .unwrap_err(),
            "EFBIG:Image too large"
        );
        assert_eq!(
            decode(
                Source {
                    format: 8,
                    width: 8192,
                    height: 4096,
                    ..Source::default()
                },
                RGBA,
                &colors
            )
            .unwrap_err(),
            "EFBIG:Image too large"
        );
        assert_eq!(
            decode(
                Source {
                    format: 7,
                    ..Source::default()
                },
                RGBA,
                &colors
            )
            .unwrap_err(),
            "EINVAL:Unsupported image encoding"
        );
        assert_eq!(
            decode(
                Source {
                    width: 1,
                    height: 1,
                    ..Source::default()
                },
                RGBA,
                &colors
            )
            .unwrap_err(),
            "ENODATA:Incorrect amount of pixel data"
        );
        assert_eq!(
            decode(
                Source {
                    format: 100,
                    ..Source::default()
                },
                RGBA,
                &colors
            )
            .unwrap_err(),
            "EBADPNG:Invalid PNG data"
        );
        assert_eq!(
            decode(
                Source {
                    format: 100,
                    compressed: true,
                    ..Source::default()
                },
                PNG_Z,
                &colors
            )
            .unwrap_err(),
            "EINVAL:Invalid image data"
        );
        for width in [1u32, 3] {
            assert_eq!(
                decode(
                    Source {
                        width,
                        height: 1,
                        compressed: true,
                        ..Source::default()
                    },
                    RGBA_Z,
                    &colors
                )
                .unwrap_err(),
                "EINVAL:Invalid image data"
            );
        }
        let compressed = Source {
            width: 2,
            height: 1,
            compressed: true,
            ..Source::default()
        };
        let mut trailing = RGBA_Z.to_vec();
        trailing.push(b'x');
        assert_eq!(
            decode(compressed, &trailing, &colors).unwrap_err(),
            "EINVAL:Invalid image data"
        );
        assert_eq!(
            decode(compressed, &RGBA_Z[..15], &colors).unwrap_err(),
            "EINVAL:Invalid image data"
        );
        let mut corrupt = RGBA_Z.to_vec();
        corrupt[10] ^= 0xff;
        assert_eq!(
            decode(compressed, &corrupt, &colors).unwrap_err(),
            "EINVAL:Invalid image data"
        );

        let png = inflate_exact(PNG_Z, 74).unwrap();
        assert_eq!(
            decode(
                Source {
                    format: 100,
                    ..Source::default()
                },
                &png[..png.len() - 1],
                &colors
            )
            .unwrap_err(),
            "EBADPNG:Invalid PNG data"
        );
        let mut bad_crc = png;
        bad_crc[30] ^= 0xff;
        assert_eq!(
            decode(
                Source {
                    format: 100,
                    ..Source::default()
                },
                &bad_crc,
                &colors
            )
            .unwrap_err(),
            "EBADPNG:Invalid PNG data"
        );
        assert_eq!(
            decode(
                Source {
                    format: 100,
                    compressed: true,
                    size: 73,
                    ..Source::default()
                },
                PNG_Z,
                &colors
            )
            .unwrap_err(),
            "EINVAL:Invalid image data"
        );
        assert_eq!(
            decode(
                Source {
                    format: 100,
                    compressed: true,
                    size: 75,
                    ..Source::default()
                },
                PNG_Z,
                &colors
            )
            .unwrap_err(),
            "EINVAL:Invalid image data"
        );
        let mut compressed_png_trailing = PNG_Z.to_vec();
        compressed_png_trailing.push(b'x');
        assert_eq!(
            decode(
                Source {
                    format: 100,
                    compressed: true,
                    size: 74,
                    ..Source::default()
                },
                &compressed_png_trailing,
                &colors
            )
            .unwrap_err(),
            "EINVAL:Invalid image data"
        );
        assert_eq!(
            decode(
                Source {
                    format: 100,
                    size: u32::MAX,
                    ..Source::default()
                },
                RGBA,
                &colors
            )
            .unwrap_err(),
            "EFBIG:Image too large"
        );
        assert_eq!(
            decode(
                Source {
                    width: 1,
                    height: 1,
                    medium: b'x',
                    ..Source::default()
                },
                RGBA,
                &colors
            )
            .unwrap_err(),
            "EINVAL:Unsupported image encoding"
        );
    }

    #[test]
    fn png_color_types_expand_to_rgba_and_preserve_alpha() {
        let colors = colors();
        let source = Source {
            format: 100,
            ..Source::default()
        };
        let rgb = encode_png(
            2,
            1,
            png::ColorType::Rgb,
            png::BitDepth::Eight,
            &[0x12, 0x34, 0x56, 0xff, 0x00, 0x80],
        );
        let raster = decode(source, &rgb, &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0xff123456, 0xffff0080]);

        let gray_alpha = encode_png(
            1,
            1,
            png::ColorType::GrayscaleAlpha,
            png::BitDepth::Eight,
            &[0x80, 0x80],
        );
        let raster = decode(source, &gray_alpha, &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0x80404040]);

        let gray = encode_png(
            2,
            1,
            png::ColorType::Grayscale,
            png::BitDepth::Eight,
            &[0x00, 0xff],
        );
        let raster = decode(source, &gray, &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0xff000000, 0xffffffff]);

        let rgb16 = encode_png(
            1,
            1,
            png::ColorType::Rgb,
            png::BitDepth::Sixteen,
            &[0xff, 0xff, 0x00, 0x00, 0x80, 0x80],
        );
        let raster = decode(source, &rgb16, &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0xffff0080]);

        let mut palette_png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut palette_png, 2, 1);
            encoder.set_color(png::ColorType::Indexed);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_palette(vec![0xff, 0x00, 0x00, 0x00, 0xff, 0x00]);
            encoder.set_trns(vec![0x80]);
            let mut writer = encoder.write_header().expect("png header");
            writer.write_image_data(&[0, 1]).expect("png data");
            writer.finish().expect("png finish");
        }
        let raster = decode(source, &palette_png, &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0x80800000, 0xff00ff00]);

        let mut huge_png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut huge_png, 1 << 20, 1 << 20);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let _writer = encoder.write_header().expect("png header");
        }
        assert_eq!(
            decode(source, &huge_png, &colors).unwrap_err(),
            "EFBIG:Image too large"
        );
    }

    #[test]
    fn local_files_are_pinned_validated_and_failure_is_uniform() {
        let colors = colors();
        let dir = TempDir::new();
        let data = dir.join("data");
        write_fixture(&data, RGBA);
        let src = Source {
            medium: b'f',
            width: 1,
            height: 1,
            size: 4,
            ..Source::default()
        };
        let raster = decode(src, path_bytes(&data), &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0x80803201]);
        assert!(data.exists());

        let offset_src = Source {
            medium: b'f',
            width: 1,
            height: 1,
            offset: 4,
            size: 4,
            ..Source::default()
        };
        let raster = decode(offset_src, path_bytes(&data), &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0xff0a141e]);

        let auto_src = Source {
            medium: b'f',
            width: 2,
            height: 1,
            ..Source::default()
        };
        let raster = decode(auto_src, path_bytes(&data), &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0x80803201, 0xff0a141e]);

        let symlink = dir.join("link-to-data");
        std::os::unix::fs::symlink(&data, &symlink).unwrap();
        let raster = decode(src, path_bytes(&symlink), &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0x80803201]);

        let zfile = dir.join("zlib");
        write_fixture(&zfile, RGBA_Z);
        let zsrc = Source {
            medium: b'f',
            width: 2,
            height: 1,
            compressed: true,
            size: RGBA_Z.len() as u32,
            ..Source::default()
        };
        let raster = decode(zsrc, path_bytes(&zfile), &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0x80803201, 0xff0a141e]);

        let png = inflate_exact(PNG_Z, 74).unwrap();
        let png_file = dir.join("image.png");
        write_fixture(&png_file, &png);
        let png_src = Source {
            medium: b'f',
            format: 100,
            ..Source::default()
        };
        let raster = decode(png_src, path_bytes(&png_file), &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0x80803201, 0xff0a141e]);

        let fifo = dir.join("fifo");
        mkfifoat(CWD, path_bytes(&fifo), Mode::RUSR | Mode::WUSR).unwrap();
        let dangling = dir.join("dangling");
        std::os::unix::fs::symlink(dir.join("missing"), &dangling).unwrap();
        let subdir = dir.join("subdir");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&subdir)
            .unwrap();
        let missing = dir.join("missing");
        for path in [
            b"".as_slice(),
            path_bytes(&subdir),
            path_bytes(&fifo),
            path_bytes(&dangling),
            path_bytes(&missing),
        ] {
            assert_eq!(
                decode(src, path, &colors).unwrap_err(),
                "EBADF:Failed to read image file"
            );
        }
        let mut with_nul = path_bytes(&data).to_vec();
        with_nul.push(0);
        assert_eq!(
            decode(src, &with_nul, &colors).unwrap_err(),
            "EBADF:Failed to read image file"
        );
        let overlong = vec![b'x'; PATH_MAX];
        assert_eq!(
            decode(src, &overlong, &colors).unwrap_err(),
            "EBADF:Failed to read image file"
        );

        let too_much = Source {
            size: 5,
            ..offset_src
        };
        assert_eq!(
            decode(too_much, path_bytes(&data), &colors).unwrap_err(),
            "EBADF:Failed to read image file"
        );
        let huge = Source {
            size: u32::MAX,
            ..src
        };
        assert_eq!(
            decode(huge, path_bytes(&data), &colors).unwrap_err(),
            "EBADF:Failed to read image file"
        );

        let huge_dimensions = Source {
            medium: b'f',
            width: u32::MAX,
            height: u32::MAX,
            ..Source::default()
        };
        assert_eq!(
            decode(huge_dimensions, path_bytes(&data), &colors).unwrap_err(),
            "EFBIG:Image too large"
        );
        let bad_format = Source {
            medium: b'f',
            format: 7,
            ..Source::default()
        };
        assert_eq!(
            decode(bad_format, path_bytes(&data), &colors).unwrap_err(),
            "EINVAL:Unsupported image encoding"
        );
        assert!(data.exists());
    }

    #[test]
    fn temporary_cleanup_never_follows_traversal_or_symlinks() {
        let colors = colors();
        let dir = TempDir::new();
        let root = dir.path();
        let file = root.join("image");
        write_fixture(&file, RGBA);
        let link = root.join("tty-graphics-protocol-link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let nested = root.join("tty-graphics-protocol");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&nested)
            .unwrap();
        let traversal = nested.join("..").join("image");
        let src = Source {
            medium: b't',
            width: 1,
            height: 1,
            offset: 4,
            size: 4,
            ..Source::default()
        };
        for path in [&link, &traversal, &file] {
            let raster = decode(src, path_bytes(path), &colors).unwrap();
            assert_eq!(raster.pixels.as_slice(), &[0xff0a141e]);
            assert!(std::fs::symlink_metadata(path).is_ok());
        }
        let mut short = src;
        short.offset = 5;
        assert_eq!(
            decode(short, path_bytes(&file), &colors).unwrap_err(),
            "EBADF:Failed to read image file"
        );
        assert!(std::fs::symlink_metadata(&file).is_ok());

        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(root, &link).unwrap();
        let through_dir = link.join("image");
        let raster = decode(src, path_bytes(&through_dir), &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0xff0a141e]);
        assert!(std::fs::symlink_metadata(&file).is_ok());

        std::fs::remove_file(&link).unwrap();
        mkfifoat(CWD, path_bytes(&link), Mode::RUSR | Mode::WUSR).unwrap();
        assert_eq!(
            decode(src, path_bytes(&link), &colors).unwrap_err(),
            "EBADF:Failed to read image file"
        );
        std::fs::remove_file(&link).unwrap();
        std::fs::rename(&file, &link).unwrap();
        let raster = decode(src, path_bytes(&link), &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0xff0a141e]);
        assert!(std::fs::symlink_metadata(&link).is_err());

        let subdir = root.join("tty-graphics-protocol-dir");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&subdir)
            .unwrap();
        let inside = subdir.join("image");
        write_fixture(&inside, RGBA);
        std::fs::set_permissions(&subdir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let raster = decode(src, path_bytes(&inside), &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0xff0a141e]);
        assert!(inside.exists());

        let hard = root.join("tty-graphics-protocol-hard");
        let hard_link = root.join("tty-graphics-protocol-hard-link");
        write_fixture(&hard, RGBA);
        std::fs::hard_link(&hard, &hard_link).unwrap();
        let raster = decode(src, path_bytes(&hard), &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0xff0a141e]);
        assert!(hard.exists() && hard_link.exists());

        assert_eq!(temporary_root_len(b"/tmp-fake/tty-graphics-protocol"), None);
        assert_eq!(
            temporary_root_len(b"/tmp/xt/tty-graphics-protocol"),
            Some(4)
        );
    }

    struct ShmGuard {
        leaf: String,
    }

    impl ShmGuard {
        fn create(contents: &[u8]) -> (Self, String) {
            let leaf = unique_name("xt-pixels-shm");
            let name = format!("/{leaf}");
            let fd = shm::open(
                name.as_bytes(),
                shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
                Mode::RUSR | Mode::WUSR,
            )
            .expect("create shm");
            let guard = Self { leaf };
            let mut written = 0;
            while written < contents.len() {
                let count = rustix::io::write(&fd, &contents[written..]).expect("write shm");
                assert!(count > 0);
                written += count;
            }
            (guard, name)
        }
    }

    impl Drop for ShmGuard {
        fn drop(&mut self) {
            let _ = shm::unlink(self.leaf.as_bytes());
        }
    }

    struct ShmPathGuard {
        path: PathBuf,
        directory: bool,
    }

    impl Drop for ShmPathGuard {
        fn drop(&mut self) {
            if self.directory {
                let _ = std::fs::remove_dir(&self.path);
            } else {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    #[test]
    fn posix_shm_reads_compressed_png_ranges_and_unlinks_owned_objects() {
        let colors = colors();
        let mut contents = vec![b'x'];
        contents.extend_from_slice(PNG_Z);
        contents.push(b'y');
        let src = Source {
            format: 100,
            medium: b's',
            compressed: true,
            offset: 1,
            size: PNG_Z.len() as u32,
            ..Source::default()
        };
        for with_slash in [true, false] {
            let (guard, name) = ShmGuard::create(&contents);
            let path = if with_slash {
                name.into_bytes()
            } else {
                name.into_bytes()[1..].to_vec()
            };
            let raster = decode(src, &path, &colors).unwrap();
            assert_eq!(raster.pixels.as_slice(), &[0x80803201, 0xff0a141e]);
            assert_eq!(
                decode(src, &path, &colors).unwrap_err(),
                "EBADF:Failed to read image file"
            );
            drop(guard);
        }

        let (guard, name) = ShmGuard::create(&contents);
        let bad = Source {
            size: PNG_Z.len() as u32 + 1,
            ..src
        };
        assert_eq!(
            decode(bad, name.as_bytes(), &colors).unwrap_err(),
            "EBADF:Failed to read image file"
        );
        let raster = decode(src, name.as_bytes(), &colors).unwrap();
        assert_eq!(raster.pixels.as_slice(), &[0x80803201, 0xff0a141e]);
        drop(guard);
    }

    #[test]
    fn shm_rejects_paths_wrong_types_and_symlinks() {
        let colors = colors();
        let src = Source {
            medium: b's',
            width: 1,
            height: 1,
            size: 4,
            ..Source::default()
        };
        let overlong = vec![b'x'; 256];
        for name in [
            b"".as_slice(),
            b"/",
            b"../x",
            b"//name",
            b"dir/x",
            b"/..",
            b".",
            overlong.as_slice(),
        ] {
            assert_eq!(
                decode(src, name, &colors).unwrap_err(),
                "EBADF:Failed to read image file"
            );
        }

        let dir = TempDir::new();
        let target = dir.join("target");
        write_fixture(&target, RGBA);
        let leaf = unique_name("xt-pixels-shm-link");
        let shm_path = PathBuf::from("/dev/shm").join(&leaf);
        std::os::unix::fs::symlink(&target, &shm_path).unwrap();
        let guard = ShmPathGuard {
            path: shm_path.clone(),
            directory: false,
        };
        assert_eq!(
            decode(src, format!("/{leaf}").as_bytes(), &colors).unwrap_err(),
            "EBADF:Failed to read image file"
        );
        assert!(std::fs::symlink_metadata(&shm_path).is_ok());
        drop(guard);

        let leaf_dir = unique_name("xt-pixels-shm-dir");
        let shm_dir = PathBuf::from("/dev/shm").join(&leaf_dir);
        std::fs::create_dir(&shm_dir).unwrap();
        let guard = ShmPathGuard {
            path: shm_dir.clone(),
            directory: true,
        };
        assert_eq!(
            decode(src, format!("/{leaf_dir}").as_bytes(), &colors).unwrap_err(),
            "EBADF:Failed to read image file"
        );
        assert!(shm_dir.is_dir());
        drop(guard);
    }
}
