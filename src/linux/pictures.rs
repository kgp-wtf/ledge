//! Pictures of files: thumbnails made from what is in them, or found in the
//! cache all Linux apps share, and icons from the person's icon theme.
//!
//! Files come from anywhere, so everything here has a limit: a picture that
//! would take too much memory gets its icon instead.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Cursor, Read, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use image::codecs::{bmp::BmpDecoder, gif::GifDecoder, webp::WebPDecoder};
use image::{ColorType, ImageDecoder, Limits};
use lofty::config::{apply_global_options, GlobalOptions, ParseOptions};
use lofty::file::TaggedFileExt;
use lofty::picture::PictureType;
use lofty::probe::Probe;
use resvg::{tiny_skia, usvg};

mod icons;

/// Premultiplied BGRA, top row first.
pub struct Pixels {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

/// The stack a thread needs for `load_image`.
pub const STACK: usize = 8 << 20;

/// What decoding one picture may use, about.
const MAX_MEMORY: u64 = 160 << 20;
/// Pictures that are read bit by bit are only limited by the time it takes.
const MAX_AREA: u64 = 300_000_000;
const MAX_SVG: u64 = 16 << 20;
const MAX_COVER: usize = 20 << 20;
/// Bigger files aren't read over a network just for their picture.
const MAX_REMOTE: u64 = 32 << 20;
/// Smaller files are quicker to read again than to look up in the cache.
const WORTH_KEEPING: u64 = 64 << 10;

/// The thumbnail (`thumbnail_only`) or the plain file icon, at most `px` on a
/// side. May take a while: call it on a worker, with a `STACK` big enough.
pub fn load_image(path: &Path, px: u32, thumbnail_only: bool) -> Option<Pixels> {
    if !path.is_absolute() {
        return None;
    }
    let px = px.clamp(1, 2048);
    // The decoders return errors for broken files, but a mistake in one of
    // them must not end the app. (Only works when panics unwind.)
    let load = || if thumbnail_only { thumbnail(path, px) } else { icons::icon(path, px) };
    catch_unwind(AssertUnwindSafe(load)).ok().flatten().map(Picture::pixels)
}

/// Opens regular files only: a pipe would block, a device could do anything.
pub fn open(path: &Path) -> Option<File> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let flags = libc::O_NONBLOCK | libc::O_NOCTTY;
    let file = OpenOptions::new().read(true).custom_flags(flags).open(path).ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

/// The start of a file, for the small text files that describe things.
fn read_text(path: &Path, most: u64) -> Option<String> {
    let mut data = Vec::new();
    open(path)?.take(most).read_to_end(&mut data).ok()?;
    Some(String::from_utf8_lossy(&data).into_owned())
}

fn extension(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

// ------------------------------------------------------------- thumbnails

enum Kind {
    Picture,
    Svg,
    Song,
    /// Other apps may have left a thumbnail for it, such as for a video.
    Other,
}

fn kind(path: &Path) -> Kind {
    match &*extension(path) {
        "jpg" | "jpeg" | "jpe" | "jfif" | "png" | "apng" | "webp" | "gif" | "bmp" | "dib" => Kind::Picture,
        "svg" | "svgz" => Kind::Svg,
        "mp3" | "flac" | "m4a" | "m4b" | "aac" | "ogg" | "oga" | "opus" | "wav" | "aif" | "aiff" | "ape" => Kind::Song,
        _ => Kind::Other,
    }
}

fn thumbnail(path: &Path, px: u32) -> Option<Picture> {
    // Before reading, so that a file that changes meanwhile looks outdated.
    let about = fs::metadata(path).ok()?;
    if !about.is_file() || about.len() == 0 {
        return None;
    }
    let kind = kind(path);
    // The cache itself is only looked at, or it would fill up with itself.
    let cache = Cache::new(path, about.mtime());
    if let Some(found) = cache.as_ref().and_then(|c| c.find(px, true)) {
        return Some(found);
    }
    let made = if matches!(kind, Kind::Other) || (about.len() > MAX_REMOTE && is_remote(about.dev())) {
        None
    } else {
        let keep = cache.as_ref().filter(|_| about.len() >= WORTH_KEEPING);
        let class = keep.and_then(|_| CLASSES.iter().find(|c| c.1 >= px));
        let make = |px| match kind {
            Kind::Svg => svg(&read_svg(path)?, px),
            Kind::Song => cover(path, px),
            _ => decode(&mut BufReader::with_capacity(64 << 10, open(path)?), px),
        };
        match (keep, class) {
            (Some(cache), Some((folder, size))) => make(*size).map(|picture| {
                // Without a cache it only takes longer the next time.
                let _ = cache.save(folder, &picture);
                picture.fit(px)
            }),
            _ => make(px),
        }
    };
    // Better too small than none.
    made.or_else(|| cache?.find(px, false))
}

/// Whether the device is reached over a network, or through a program that may
/// do that. Btrfs has devices of its own that aren't listed; those are local.
fn is_remote(device: u64) -> bool {
    let id = format!("{}:{}", libc::major(device), libc::minor(device));
    fs::read_to_string("/proc/self/mountinfo").is_ok_and(|mounts| is_remote_in(&mounts, &id))
}

fn is_remote_in(mounts: &str, id: &str) -> bool {
    mounts.lines().any(|line| {
        let kind = line.split_once(" - ").and_then(|(_, rest)| rest.split(' ').next()).unwrap_or_default();
        line.split(' ').nth(2) == Some(id)
            && (kind.starts_with("nfs")
                || kind.starts_with("fuse.")
                || matches!(kind, "cifs" | "smb3" | "smbfs" | "9p" | "afs" | "ceph" | "davfs"))
    })
}

/// The front cover inside a song.
fn cover(path: &Path, px: u32) -> Option<Picture> {
    apply_global_options(GlobalOptions::new().allocation_limit(MAX_COVER));
    let probe = Probe::new(BufReader::new(open(path)?));
    let probe = probe.options(ParseOptions::new().read_properties(false)).guess_file_type().ok()?;
    let file = probe.read().ok()?;
    let all = || file.tags().iter().flat_map(|tag| tag.pictures());
    let best = all().find(|p| p.pic_type() == PictureType::CoverFront).or_else(|| all().next())?;
    decode(&mut Cursor::new(best.data()), px)
}

// --------------------------------------------------------------- pictures

/// Premultiplied RGBA, top row first.
struct Picture {
    w: u32,
    h: u32,
    data: Vec<u8>,
}

impl Picture {
    fn pixels(mut self) -> Pixels {
        self.data.chunks_exact_mut(4).for_each(|p| p.swap(0, 2));
        Pixels { w: self.w, h: self.h, data: self.data }
    }

    /// At most `px` on a side.
    fn fit(self, px: u32) -> Picture {
        if self.w.max(self.h) <= px {
            return self;
        }
        let mut small = Shrink::new(self.w, self.h, px);
        self.data.chunks_exact(self.w as usize * 4).for_each(|row| small.row(row));
        small.done()
    }

    /// As cameras want it: 1 to 8, see the EXIF standard.
    fn turned(self, orientation: u16) -> Picture {
        if !(2..=8).contains(&orientation) {
            return self;
        }
        let (w, h) = (self.w as usize, self.h as usize);
        let (new_w, new_h) = if orientation >= 5 { (h, w) } else { (w, h) };
        let mut data = Vec::with_capacity(self.data.len());
        for y in 0..new_h {
            for x in 0..new_w {
                let (from_x, from_y) = match orientation {
                    2 => (w - 1 - x, y),
                    3 => (w - 1 - x, h - 1 - y),
                    4 => (x, h - 1 - y),
                    5 => (y, x),
                    6 => (y, h - 1 - x),
                    7 => (w - 1 - y, h - 1 - x),
                    _ => (w - 1 - y, x),
                };
                let at = (from_y * w + from_x) * 4;
                data.extend_from_slice(&self.data[at..at + 4]);
            }
        }
        Picture { w: new_w as u32, h: new_h as u32, data }
    }

    /// Plain RGBA, as files have it.
    fn straight(&self) -> Vec<u8> {
        let mut data = self.data.clone();
        for p in data.chunks_exact_mut(4) {
            let a = p[3] as u32;
            if a != 0 && a != 255 {
                p[..3].iter_mut().for_each(|c| *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8);
            }
        }
        data
    }
}

/// `(w, h)` made to fit into `px`, never bigger than it is.
fn fitted(w: u32, h: u32, px: u32) -> (u32, u32) {
    let most = w.max(h).max(1) as u64;
    if most <= px as u64 {
        return (w, h);
    }
    let side = |s: u32| ((s as u64 * px as u64 + most / 2) / most).max(1) as u32;
    (side(w), side(h))
}

/// Makes a picture smaller while its rows arrive, so that it never has to be in
/// memory as a whole. Every new pixel is the mean of the area it covers.
struct Shrink {
    from: (u32, u32),
    to: (u32, u32),
    /// For each old column: the new one it starts in, and how much of it and
    /// of the next one it covers.
    columns: Vec<(u32, f32, f32)>,
    /// The new row so far, and the old one made narrower.
    sum: Vec<f32>,
    narrow: Vec<[f32; 4]>,
    y: u32,
    data: Vec<u8>,
}

impl Shrink {
    fn new(w: u32, h: u32, px: u32) -> Shrink {
        let to = fitted(w, h, px);
        let columns = if to.0 == w { Vec::new() } else { (0..w).map(|x| share(x, w, to.0)).collect() };
        let row = to.0 as usize * 4;
        let data = Vec::with_capacity(row * to.1 as usize);
        Shrink { from: (w, h), to, columns, sum: vec![0.0; row], narrow: vec![[0.0; 4]; to.0 as usize], y: 0, data }
    }

    /// The next row, premultiplied RGBA.
    fn row(&mut self, row: &[u8]) {
        if self.y >= self.from.1 {
            return;
        }
        if self.from == self.to {
            self.y += 1;
            return self.data.extend_from_slice(row);
        }
        let line = &mut self.narrow;
        if self.columns.is_empty() {
            line.as_flattened_mut().iter_mut().zip(row).for_each(|(to, c)| *to = *c as f32);
        } else {
            line.fill([0.0; 4]);
            for (p, &(x, here, next)) in row.chunks_exact(4).zip(&self.columns) {
                let p = [p[0] as f32, p[1] as f32, p[2] as f32, p[3] as f32];
                let to = &mut line[x as usize];
                // Written out, as this runs for every pixel of big pictures.
                *to = [to[0] + p[0] * here, to[1] + p[1] * here, to[2] + p[2] * here, to[3] + p[3] * here];
                if next > 0.0 {
                    let to = &mut line[x as usize + 1];
                    *to = [to[0] + p[0] * next, to[1] + p[1] * next, to[2] + p[2] * next, to[3] + p[3] * next];
                }
            }
        }
        let (y, here, next) = share(self.y, self.from.1, self.to.1);
        self.sum.iter_mut().zip(line.as_flattened()).for_each(|(to, c)| *to += c * here);
        self.y += 1;
        // The next old row belongs to another new one: this one is complete.
        if self.y == self.from.1 || share(self.y, self.from.1, self.to.1).0 != y || next > 0.0 {
            self.data.extend(self.sum.iter().map(|c| (c + 0.5) as u8));
            self.sum.iter_mut().zip(line.as_flattened()).for_each(|(to, c)| *to = c * next);
        }
    }

    fn done(mut self) -> Picture {
        self.data.resize(self.to.0 as usize * self.to.1 as usize * 4, 0);
        Picture { w: self.to.0, h: self.to.1, data: self.data }
    }
}

/// Where the `i`th of `from` parts lies among `to` bigger ones: the first it
/// touches, and what it adds to that and to the one after.
fn share(i: u32, from: u32, to: u32) -> (u32, f32, f32) {
    let (i, from, to) = (i as u64, from as u64, to as u64);
    let (start, end) = (i * to, (i + 1) * to);
    let first = start / from;
    let edge = (first + 1) * from;
    let part = |n: u64| n as f32 / from as f32;
    (first as u32, part(end.min(edge) - start), part(end.saturating_sub(edge)))
}

fn premultiply(p: &mut [u8]) {
    let a = p[3] as u32;
    if a != 255 {
        p[..3].iter_mut().for_each(|c| *c = ((*c as u32 * a + 127) / 255) as u8);
    }
}

/// Turns a row of 1 to 4 bytes per pixel into premultiplied RGBA.
fn to_rgba(row: &[u8], channels: usize, out: &mut Vec<u8>) {
    out.clear();
    match channels {
        1 => row.iter().for_each(|&v| out.extend_from_slice(&[v, v, v, 255])),
        2 => row.chunks_exact(2).for_each(|p| out.extend_from_slice(&[p[0], p[0], p[0], p[1]])),
        3 => row.chunks_exact(3).for_each(|p| out.extend_from_slice(&[p[0], p[1], p[2], 255])),
        _ => out.extend_from_slice(row),
    }
    if channels % 2 == 0 {
        out.chunks_exact_mut(4).for_each(premultiply);
    }
}

fn shrink_all(data: &[u8], w: u32, h: u32, channels: usize, px: u32) -> Picture {
    let mut small = Shrink::new(w, h, px);
    let mut line = Vec::new();
    for row in data.chunks_exact(w as usize * channels) {
        to_rgba(row, channels, &mut line);
        small.row(&line);
    }
    small.done()
}

// --------------------------------------------------------------- decoders

/// One type for files and memory, so that the decoders are there only once.
trait Source: BufRead + Seek {}
impl<T: BufRead + Seek> Source for T {}

/// Any picture except SVG, at most `px` on a side. Goes by what is in the file:
/// names are often wrong.
fn decode(mut file: &mut dyn Source, px: u32) -> Option<Picture> {
    let mut start = [0; 12];
    file.read_exact(&mut start).ok()?;
    file.rewind().ok()?;
    match &start {
        [0xff, 0xd8, ..] => jpeg(file, px),
        [0x89, b'P', b'N', b'G', ..] => png(file, px),
        [b'G', b'I', b'F', b'8', ..] => other(GifDecoder::new(file).ok()?, px),
        [b'B', b'M', ..] => other(BmpDecoder::new(&mut file).ok()?, px),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P'] => other(WebPDecoder::new(file).ok()?, px),
        _ => None,
    }
}

/// The decoders that need the whole picture in memory.
fn other(mut decoder: impl ImageDecoder, px: u32) -> Option<Picture> {
    let (w, h) = decoder.dimensions();
    let size = decoder.total_bytes();
    if w == 0 || h == 0 || size > MAX_MEMORY {
        return None;
    }
    let channels = match decoder.color_type() {
        ColorType::L8 => 1,
        ColorType::La8 => 2,
        ColorType::Rgb8 => 3,
        ColorType::Rgba8 => 4,
        _ => return None,
    };
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_MEMORY);
    decoder.set_limits(limits).ok()?;
    let orientation = decoder.orientation().map_or(1, |o| o.to_exif());
    let mut data = vec![0; size as usize];
    decoder.read_image(&mut data).ok()?;
    Some(shrink_all(&data, w, h, channels, px).turned(orientation.into()))
}

fn png(file: &mut dyn Source, px: u32) -> Option<Picture> {
    let mut decoder = png::Decoder::new_with_limits(file, png::Limits { bytes: MAX_MEMORY as usize });
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    let mut reader = decoder.read_info().ok()?;
    let (w, h) = reader.info().size();
    if w as u64 * h as u64 > MAX_AREA {
        return None;
    }
    let channels = reader.output_color_type().0.samples();
    let orientation = reader.info().exif_metadata.as_ref().map_or(1, |exif| Exif::read(exif).orientation);
    if reader.info().interlaced {
        // The rows come in several rounds.
        let size = reader.output_buffer_size().filter(|&n| n as u64 <= MAX_MEMORY)?;
        let mut data = vec![0; size];
        reader.next_frame(&mut data).ok()?;
        return Some(shrink_all(&data, w, h, channels, px).turned(orientation));
    }
    let mut small = Shrink::new(w, h, px);
    let mut line = Vec::new();
    for _ in 0..h {
        to_rgba(reader.next_row().ok()??.data(), channels, &mut line);
        small.row(&line);
    }
    Some(small.done().turned(orientation))
}

fn jpeg(mut file: &mut dyn Source, px: u32) -> Option<Picture> {
    let head = JpegHead::read(&mut file)?;
    let exif = Exif::read(&head.exif);
    if head.w as u64 * head.h as u64 > MAX_AREA || head.memory > MAX_MEMORY {
        // Cameras leave a small picture inside the big one.
        let small = head.exif.get(exif.thumbnail?)?;
        // Not one with another one inside.
        if JpegHead::read(&mut Cursor::new(small))?.memory > 0 {
            return None;
        }
        return Some(jpeg_data(Cursor::new(small), px)?.turned(exif.orientation));
    }
    file.rewind().ok()?;
    Some(jpeg_data(file, px)?.turned(exif.orientation))
}

fn jpeg_data(file: impl Read, px: u32) -> Option<Picture> {
    // As one type, or the decoder would be in the program twice.
    let mut file = file;
    let mut decoder = jpeg_decoder::Decoder::new(&mut file as &mut dyn Read);
    decoder.set_max_decoding_buffer_size(MAX_MEMORY as usize);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    let (w, h) = fitted(info.width.into(), info.height.into(), px);
    // Skips detail that would be lost anyway, which saves most of the work.
    let (w, h) = decoder.scale(w as u16, h as u16).ok()?;
    let (w, h) = (w as u32, h as u32);
    let mut data = decoder.decode().ok()?;
    let channels = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 => 1,
        jpeg_decoder::PixelFormat::RGB24 => 3,
        jpeg_decoder::PixelFormat::CMYK32 => {
            for p in data.chunks_exact_mut(4) {
                let k = 255 - p[3] as u32;
                p[..3].iter_mut().for_each(|c| *c = ((255 - *c as u32) * k / 255) as u8);
                p[3] = 255;
            }
            4
        }
        _ => return None,
    };
    if w == 0 || h == 0 || data.len() < w as usize * h as usize * channels {
        return None;
    }
    Some(shrink_all(&data, w, h, channels, px))
}

/// What a JPEG says about itself before the picture starts.
struct JpegHead {
    w: u16,
    h: u16,
    /// What must be kept of the whole picture before any of it can be shown:
    /// nothing for simple files, a lot for progressive ones.
    memory: u64,
    exif: Vec<u8>,
}

impl JpegHead {
    fn read(file: &mut dyn Source) -> Option<JpegHead> {
        let mut two = [0; 2];
        file.read_exact(&mut two).ok()?;
        let mut head = JpegHead { w: 0, h: 0, memory: 0, exif: Vec::new() };
        let (mut parts, mut whole) = (0, 0);
        // Real files have a few dozen parts at most.
        for _ in 0..1000 {
            let mut byte = [0];
            while byte[0] != 0xff {
                file.read_exact(&mut byte).ok()?;
            }
            while byte[0] == 0xff {
                file.read_exact(&mut byte).ok()?;
            }
            let marker = byte[0];
            if matches!(marker, 0 | 1 | 0xd0..=0xd9) {
                continue;
            }
            file.read_exact(&mut two).ok()?;
            let size = u16::from_be_bytes(two).checked_sub(2)?;
            let wanted = matches!(marker, 0xc0..=0xc2 | 0xda) || (marker == 0xe1 && head.exif.is_empty());
            if !wanted {
                file.seek_relative(size.into()).ok()?;
                continue;
            }
            let mut data = vec![0; size.into()];
            file.read_exact(&mut data).ok()?;
            match marker {
                0xe1 => {
                    if let Some(exif) = data.strip_prefix(b"Exif\0\0") {
                        head.exif = exif.to_vec();
                    }
                }
                0xda => {
                    // All colours at once can be shown right away.
                    if data.first() != Some(&parts) {
                        head.memory = whole;
                    }
                    return (parts > 0).then_some(head);
                }
                _ => {
                    head.h = u16::from_be_bytes([*data.get(1)?, *data.get(2)?]);
                    head.w = u16::from_be_bytes([*data.get(3)?, *data.get(4)?]);
                    parts = *data.get(5)?;
                    let sizes = data.get(6..)?.chunks_exact(3).map(|c| ((c[1] >> 4) as u64, (c[1] & 15) as u64));
                    let most = |a: u64, b: u64| a.max(b).max(1);
                    let (x, y, all) = sizes.fold((1, 1, 0), |(x, y, all), (h, v)| (most(x, h), most(y, v), all + h * v));
                    // Two bytes for each value.
                    whole = head.w as u64 * head.h as u64 * all * 2 / (x * y);
                    if marker == 0xc2 {
                        head.memory = whole;
                    }
                }
            }
        }
        None
    }
}

/// The parts of EXIF data that matter here.
struct Exif {
    orientation: u16,
    thumbnail: Option<std::ops::Range<usize>>,
}

impl Exif {
    fn read(data: &[u8]) -> Exif {
        let mut found = Exif { orientation: 1, thumbnail: None };
        found.fill(data);
        found
    }

    fn fill(&mut self, data: &[u8]) -> Option<()> {
        let little = match data.get(..4)? {
            b"II*\0" => true,
            b"MM\0*" => false,
            _ => return None,
        };
        let short = |at: usize| {
            let b = data.get(at..at.checked_add(2)?)?.try_into().ok()?;
            Some(if little { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) })
        };
        let long = |at: usize| {
            let b = data.get(at..at.checked_add(4)?)?.try_into().ok()?;
            Some(if little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) } as usize)
        };
        // The first list is about the picture, the second about the small one.
        let mut list = long(4)?;
        let (mut start, mut size) = (None, None);
        for second in [false, true] {
            let count = short(list)? as usize;
            for i in 0..count {
                let at = list + 2 + i * 12;
                match (second, short(at)?) {
                    (false, 0x112) => self.orientation = short(at + 8)?,
                    (true, 0x201) => start = long(at + 8),
                    (true, 0x202) => size = long(at + 8),
                    _ => {}
                }
            }
            if !second {
                list = long(list + 2 + count * 12)?;
            }
        }
        self.thumbnail = Some(start?..start?.checked_add(size?)?);
        Some(())
    }
}

/// The text of an SVG file, which may be compressed.
fn read_svg(path: &Path) -> Option<String> {
    let mut file = BufReader::new(open(path)?);
    let mut data = Vec::new();
    let read = if file.fill_buf().ok()?.starts_with(&[0x1f, 0x8b]) {
        flate2::bufread::GzDecoder::new(file).take(MAX_SVG + 1).read_to_end(&mut data)
    } else {
        file.take(MAX_SVG + 1).read_to_end(&mut data)
    };
    if read.ok()? as u64 > MAX_SVG {
        return None;
    }
    String::from_utf8(data).ok()
}

/// Drawn to fill `px`, as it has no size of its own that matters. `None` also
/// if nothing can be seen.
fn svg(text: &str, px: u32) -> Option<Picture> {
    let images = usvg::ImageHrefResolver {
        // Pictures inside go through the limits here too.
        resolve_data: Box::new(|mime, data, options, resolvers| {
            if mime == "image/svg+xml" || data.trim_ascii_start().starts_with(b"<") {
                let tree = usvg::Tree::from_data_nested(&data, options, resolvers).ok()?;
                return Some(usvg::ImageKind::SVG(tree));
            }
            let small = decode(&mut Cursor::new(&**data), 1024)?;
            Some(usvg::ImageKind::PNG(Arc::new(encode(&small, &[]).ok()?)))
        }),
        // Other files are none of its business.
        resolve_string: Box::new(|_, _, _| None),
    };
    let resolvers = usvg::Resolvers { image_href: images, ..Default::default() };
    let tree = usvg::Tree::from_str(text, &usvg::Options::default(), &resolvers).ok()?;
    let (w, h) = (tree.size().width(), tree.size().height());
    let scale = px as f32 / w.max(h);
    let side = |s: f32| ((s * scale).round() as u32).clamp(1, px);
    let mut out = tiny_skia::Pixmap::new(side(w), side(h))?;
    resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale), &mut out.as_mut());
    let (w, h) = (out.width(), out.height());
    let data = out.take();
    data.chunks_exact(4).any(|p| p[3] != 0).then_some(Picture { w, h, data })
}

fn encode(picture: &Picture, texts: &[(&str, String)]) -> Result<Vec<u8>, png::EncodingError> {
    let mut data = Vec::new();
    let mut encoder = png::Encoder::new(&mut data, picture.w, picture.h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_compression(png::Compression::Fast);
    for (name, text) in texts {
        encoder.add_text_chunk(name.to_string(), text.clone())?;
    }
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&picture.straight())?;
    writer.finish()?;
    Ok(data)
}

// ------------------------------------------------------- the shared cache

/// The sizes in the cache, by folder.
const CLASSES: [(&str, u32); 4] = [("normal", 128), ("large", 256), ("x-large", 512), ("xx-large", 1024)];

/// The person's own folder for things like this.
fn home_dir(variable: &str, usual: &str) -> Option<PathBuf> {
    let set = std::env::var_os(variable).map(PathBuf::from).filter(|p| p.is_absolute());
    set.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(usual)).filter(|p| p.is_absolute()))
}

/// The place of one file in the cache that freedesktop.org describes.
struct Cache {
    root: PathBuf,
    uri: String,
    /// The same file as Qt writes it, if that is different.
    other: Option<String>,
    modified: i64,
}

impl Cache {
    /// `None` for files that are in the cache themselves.
    fn new(path: &Path, modified: i64) -> Option<Cache> {
        let root = home_dir("XDG_CACHE_HOME", ".cache")?.join("thumbnails");
        if path.starts_with(&root) {
            return None;
        }
        if let (Ok(real), Ok(root)) = (fs::canonicalize(path), fs::canonicalize(&root)) {
            if real.starts_with(root) {
                return None;
            }
        }
        let uri = file_uri(path, b"!$&'()*+,-./:=@_~");
        let other = Some(file_uri(path, b"!$&'()*+,-./:=@_~;[]")).filter(|other| *other != uri);
        Some(Cache { root, uri, other, modified })
    }

    /// A thumbnail of at least `px`, or with `big` false a smaller one.
    fn find(&self, px: u32, big: bool) -> Option<Picture> {
        let look = |&(folder, _): &(&str, u32)| {
            let read = |uri: &String| self.read(folder, uri, px);
            read(&self.uri).or_else(|| read(self.other.as_ref()?))
        };
        if big {
            CLASSES.iter().filter(|c| c.1 >= px).find_map(look)
        } else {
            CLASSES.iter().rev().filter(|c| c.1 < px).find_map(look)
        }
    }

    fn read(&self, folder: &str, uri: &str, px: u32) -> Option<Picture> {
        let mut file = BufReader::new(open(&self.root.join(folder).join(name(uri)))?);
        let mut decoder = png::Decoder::new_with_limits(&mut file, png::Limits { bytes: 1 << 20 });
        decoder.set_ignore_iccp_chunk(true);
        let info = decoder.read_header_info().ok()?;
        if info.width.max(info.height) > 2048 {
            return None;
        }
        let reader = decoder.read_info().ok()?;
        let info = reader.info();
        let text = |key: &str| {
            let plain = info.uncompressed_latin1_text.iter().find(|t| t.keyword == key).map(|t| t.text.clone());
            let packed = || info.compressed_latin1_text.iter().find(|t| t.keyword == key)?.get_text().ok();
            let wide = || info.utf8_text.iter().find(|t| t.keyword == key)?.get_text().ok();
            plain.or_else(packed).or_else(wide)
        };
        // Some programs add a fraction of a second.
        let time = text("Thumb::MTime")?;
        let same = time.split('.').next()?.trim().parse() == Ok(self.modified);
        if !same || text("Thumb::URI").is_some_and(|found| found != uri) {
            return None;
        }
        drop(reader);
        file.rewind().ok()?;
        png(&mut file, px)
    }

    /// Never leaves half a file behind for others to find.
    fn save(&self, folder: &str, picture: &Picture) -> std::io::Result<()> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let texts = [
            ("Thumb::URI", self.uri.clone()),
            ("Thumb::MTime", self.modified.to_string()),
            ("Software", "Ledge".to_string()),
        ];
        let data = encode(picture, &texts).map_err(std::io::Error::other)?;
        let folder = self.root.join(folder);
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&folder)?;
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let new = folder.join(format!(".ledge-{}-{count}", std::process::id()));
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
        let done = file.write_all(&data).and_then(|_| fs::rename(&new, folder.join(name(&self.uri))));
        if done.is_err() {
            let _ = fs::remove_file(&new);
        }
        done
    }
}

fn name(uri: &str) -> String {
    let mut name: String = md5(uri.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    name += ".png";
    name
}

fn file_uri(path: &Path, plain: &[u8]) -> String {
    let mut uri = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || plain.contains(&b) {
            uri.push(b as char);
        } else {
            uri += &format!("%{b:02X}");
        }
    }
    uri
}

/// Only for names in the cache, where the standard wants it.
fn md5(data: &[u8]) -> [u8; 16] {
    const TURNS: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];
    let mut data = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    data.push(0x80);
    data.resize(data.len().next_multiple_of(64), 0);
    if data.len() as u64 * 8 < bits + 72 {
        data.resize(data.len() + 64, 0);
    }
    let end = data.len() - 8;
    data[end..].copy_from_slice(&bits.to_le_bytes());

    let mut state = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476];
    for block in data.chunks_exact(64) {
        let [mut a, mut b, mut c, mut d] = state;
        for i in 0..64 {
            let (mix, word) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), 7 * i % 16),
            };
            let word = u32::from_le_bytes([0, 1, 2, 3].map(|n| block[word * 4 + n]));
            let sine = (((i + 1) as f64).sin().abs() * 4294967296.0) as u32;
            let sum = a.wrapping_add(mix).wrapping_add(sine).wrapping_add(word);
            (a, d, c) = (d, c, b);
            b = b.wrapping_add(sum.rotate_left(TURNS[i / 16][i % 4]));
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d]) {
            *s = s.wrapping_add(v);
        }
    }
    let mut out = [0; 16];
    out.chunks_exact_mut(4).zip(state).for_each(|(o, s)| o.copy_from_slice(&s.to_le_bytes()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One colour per pixel: its place in the red and green parts.
    fn grid(w: u32, h: u32) -> Picture {
        let data = (0..h).flat_map(|y| (0..w).flat_map(move |x| [x as u8 * 10, y as u8 * 10, 0, 255])).collect();
        Picture { w, h, data }
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ledge-pics-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn names_in_the_cache() {
        let hex = |text: &str| name(text).trim_end_matches(".png").to_string();
        assert_eq!(hex(""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex("message digest"), "f96b697d7cb7938d525a2f31aaf161d0");
        let long = "12345678901234567890123456789012345678901234567890123456789012345678901234567890";
        assert_eq!(hex(long), "57edf4a22be3c955ac49da2e2107b67a");
        // The example in the standard.
        assert_eq!(hex("file:///home/jens/photos/me.png"), "c6ee772d9e49320e97ec29a7eb5b1697");
        let uri = file_uri(Path::new("/a b/ü#(1);.png"), b"!$&'()*+,-./:=@_~");
        assert_eq!(uri, "file:///a%20b/%C3%BC%23(1)%3B.png");
    }

    #[test]
    fn turns_like_cameras_say() {
        let at = |p: &Picture, x: u32, y: u32| {
            let i = ((y * p.w + x) * 4) as usize;
            (p.data[i] / 10, p.data[i + 1] / 10)
        };
        // What ends up in the top left corner, and to the right of it.
        let corners = [(1, (0, 0), (1, 0)), (2, (2, 0), (1, 0)), (3, (2, 1), (1, 1)), (4, (0, 1), (1, 1)),
            (5, (0, 0), (0, 1)), (6, (0, 1), (0, 0)), (7, (2, 1), (2, 0)), (8, (2, 0), (2, 1))];
        for (orientation, first, second) in corners {
            let turned = grid(3, 2).turned(orientation);
            assert_eq!((turned.w, turned.h), if orientation > 4 { (2, 3) } else { (3, 2) });
            assert_eq!((at(&turned, 0, 0), at(&turned, 1, 0)), (first, second), "{orientation}");
        }
        assert_eq!(grid(3, 2).turned(99).w, 3);
    }

    #[test]
    fn shrinks_evenly() {
        for (w, h, px) in [(7, 5, 3), (100, 1, 9), (1, 100, 9), (64, 64, 16), (13, 200, 199), (5000, 3, 1)] {
            let all = vec![200u8; (w * h * 4) as usize];
            let small = shrink_all(&all, w, h, 3, px.max(1)).data;
            assert!(small.chunks(4).all(|p| (199..=200).contains(&p[0]) && p[3] >= 254), "{w} {h} {px}");
            let picture = Picture { w, h, data: all }.fit(px);
            assert_eq!((picture.w, picture.h), fitted(w, h, px));
            assert_eq!(picture.data.len() as u32, picture.w * picture.h * 4);
        }
        let halves = Picture { w: 4, h: 1, data: [[0u8, 0, 0, 0], [100, 100, 100, 100], [50; 4], [250; 4]].concat() };
        assert_eq!(halves.fit(2).data, [[50; 4], [150; 4]].concat());
        assert_eq!(fitted(10, 20, 30), (10, 20));
    }

    #[test]
    fn keeps_thumbnails() {
        let dir = temp("cache");
        let cache = |modified| Cache { root: dir.join("t"), uri: "file:///x".into(), other: None, modified };
        assert!(cache(5).find(50, true).is_none());
        let mut picture = grid(20, 10);
        picture.data[..4].copy_from_slice(&[40, 20, 0, 80]);
        cache(5).save("large", &picture).unwrap();
        let found = cache(5).find(200, true).unwrap();
        assert_eq!((found.w, found.h), (20, 10));
        assert_eq!(found.data, picture.data);
        assert_eq!(cache(5).find(10, true).unwrap().w, 10);
        assert!(cache(5).find(300, true).is_none() && cache(5).find(300, false).is_some());
        assert!(cache(6).find(50, true).is_none(), "the file has changed");
        let mode = |path: PathBuf| fs::metadata(path).unwrap().mode() & 0o777;
        assert_eq!(mode(dir.join("t/large")), 0o700);
        assert_eq!(mode(dir.join("t/large").join(name("file:///x"))), 0o600);
        assert_eq!(fs::read_dir(dir.join("t/large")).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn knows_networks() {
        let mounts = "36 35 98:0 /a /mnt rw,noatime master:1 - ext4 /dev/root rw\n37 35 0:44 / /net rw - nfs4 host:/x rw\n\
            38 35 0:45 / /usb rw shared:2 - fuseblk /dev/sdb1 rw\n39 35 0:46 / /ssh rw - fuse.sshfs me: rw\n";
        let remote = ["98:0", "0:44", "0:45", "0:46", "0:4", "9:9"].map(|id| is_remote_in(mounts, id));
        assert_eq!(remote, [false, true, false, true, false, false]);
        assert!(!is_remote(fs::metadata("/").unwrap().dev()));
    }

    #[test]
    fn deep_drawings_fit_on_the_stack() {
        let run = || {
            let (open, close) = ("<g opacity='.99'>".repeat(1000), "</g>".repeat(1000));
            let start = "<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'>";
            svg(&format!("{start}{open}<path d='M0 0h9v9z'/>{close}</svg>"), 64).is_some()
        };
        assert!(std::thread::Builder::new().stack_size(STACK).spawn(run).unwrap().join().unwrap());
    }

    #[test]
    fn odd_files_are_no_pictures() {
        let dir = temp("odd");
        let load = |name: &str, data: &[u8]| {
            fs::write(dir.join(name), data).unwrap();
            load_image(&dir.join(name), 64, true)
        };
        assert!(load("empty.png", b"").is_none() && load("text.jpg", b"hello, this is text").is_none());
        assert!(load("cut.jpg", &[0xff, 0xd8, 0xff, 0xe0]).is_none());
        assert!(load("blank.svg", b"<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'/>").is_none());
        let deep = format!("<svg xmlns='http://www.w3.org/2000/svg'>{}", "<g>".repeat(200_000));
        assert!(load("deep.svg", deep.as_bytes()).is_none());
        assert!(load_image(&dir, 64, true).is_none() && load_image(Path::new("a.png"), 64, true).is_none());
        let red = load("red.svg", b"<svg xmlns='http://www.w3.org/2000/svg' width='4' height='2'><rect width='4' height='2' fill='red'/></svg>");
        let red = red.unwrap();
        assert_eq!((red.w, red.h, &red.data[..4]), (64, 32, &[0, 0, 255, 255][..]));
        // A pipe would block whoever opens it.
        let pipe = std::ffi::CString::new(dir.join("pipe.png").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        assert!(load_image(&dir.join("pipe.png"), 64, true).is_none());
        fs::remove_dir_all(dir).unwrap();
    }
}
