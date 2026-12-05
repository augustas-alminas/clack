//! The lossless stream behind a screen recording.
//!
//! A recording covers one fixed region. Each frame stores only the 32×32 tiles that changed
//! since the previous frame, merged into rectangles that are compressed independently (in
//! parallel when there is enough of them). Now and then a frame stores the whole region (a key
//! frame), so a player seeks by decoding one key plus a bounded run of changes. The mouse
//! cursor is not in the pixels: every frame carries its position and shape id, and each shape is
//! stored once, so the cursor can be shown or hidden after recording. Mouse clicks (for click
//! highlights) are kept with the index in memory, not in the file.
//!
//! The file lives in the temp folder and is deleted when its handle closes (also on a crash).
//! GIF and MP4 are rendered from it at export.
//!
//! Layout: a 24-byte header (magic, width, height, tile size), then records of
//! `tag u8, payload length u32, payload`. A frame payload is `t_us u64, flags u8, cursor x i32,
//! cursor y i32, cursor shape u32, rect count u32` followed by `x, y, w, h u32, codec u8,
//! length u32, data` per rectangle. A shape payload is `id, kind, w, h, pitch u32, hot x,
//! hot y i32, data`. All little-endian.

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE};

pub const TILE: usize = 32;
/// Rows per compressed rectangle at most, so a key frame splits into enough pieces to spread
/// over the cores.
const MAX_RECT_ROWS: usize = 64;
/// A key frame is written once the changes since the last key reach this multiple of its size
/// in the file (bounds the reading of a seek)...
const KEY_RATIO: u64 = 2;
/// ...or this many whole regions of changed pixels (bounds the decoding of a seek: flat
/// content compresses to almost nothing but still costs its pixels to decode)...
const KEY_PIXELS: u64 = 3;
/// ...or after this many frames with changes (bounds the number of reads of a seek).
const KEY_FRAMES: u32 = 600;
/// `Codec::Auto` tries QOI as well when LZ4 leaves more than 1/this of the raw size.
const AUTO_LZ4_RATIO: usize = 8;
/// Below this many bytes of pixels, diffing and compression stay on the calling thread.
const PAR_MIN_BYTES: usize = 512 * 1024;

const MAGIC: &[u8; 8] = b"CLACKRC1";
const HEADER_LEN: u64 = 24;
const TAG_FRAME: u8 = 1;
const TAG_SHAPE: u8 = 2;
const FRAME_HEAD: usize = 25;
const RECT_HEAD: usize = 21;
const FLAG_KEY: u8 = 1;
const FLAG_CURSOR_VISIBLE: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    /// Stored as is (used when compression would not make a rectangle smaller).
    Raw = 0,
    Qoi = 1,
    Lz4 = 2,
    /// Writer setting, never stored: LZ4 (fast, best on flat UI), and QOI as well where LZ4
    /// does poorly (photos, video); the smaller one is kept.
    Auto = 3,
}

impl Codec {
    fn from_u8(v: u8) -> io::Result<Codec> {
        match v {
            0 => Ok(Codec::Raw),
            1 => Ok(Codec::Qoi),
            2 => Ok(Codec::Lz4),
            _ => Err(bad("unknown codec")),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Codec::Raw => "raw",
            Codec::Qoi => "qoi",
            Codec::Lz4 => "lz4",
            Codec::Auto => "auto",
        }
    }
}

/// A pixel rectangle inside the region.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixRect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl PixRect {
    pub fn new(x: usize, y: usize, w: usize, h: usize) -> PixRect {
        PixRect { x, y, w, h }
    }
}

pub const NO_SHAPE: u32 = u32::MAX;

/// Cursor state of a frame: top-left of the shape in region pixels (may lie outside).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    /// Index into `Recording::shapes`, `NO_SHAPE` until one is known.
    pub shape: u32,
}

impl Default for Cursor {
    fn default() -> Cursor {
        Cursor { x: 0, y: 0, visible: false, shape: NO_SHAPE }
    }
}

/// A mouse button press during the recording, at the pointer's hot spot in region pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Click {
    /// Time since the start of the recording (pauses removed).
    pub t_us: u64,
    pub x: i32,
    pub y: i32,
    /// The secondary (usually right) button.
    pub secondary: bool,
}

/// A pointer shape as Desktop Duplication delivers it (`kind`: 1 monochrome, 2 color,
/// 4 masked color).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorShape {
    pub kind: u32,
    pub w: u32,
    pub h: u32,
    pub pitch: u32,
    pub hot_x: i32,
    pub hot_y: i32,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, Debug)]
pub struct FrameEntry {
    /// Time since the start of the recording (pauses removed).
    pub t_us: u64,
    pub offset: u64,
    pub len: u32,
    pub key: bool,
    /// Number of pixel rectangles (0: only the cursor changed).
    pub rects: u32,
    pub cursor: Cursor,
}

/// What one `Writer::push` did, with timings for the harness.
#[derive(Clone, Copy, Debug, Default)]
pub struct PushInfo {
    pub written: bool,
    pub key: bool,
    pub rects: usize,
    /// Bytes of changed pixels before compression.
    pub raw: usize,
    /// Bytes written to the file.
    pub bytes: usize,
    pub diff_us: u32,
    pub encode_us: u32,
    pub write_us: u32,
}

pub struct Writer {
    out: BufWriter<File>,
    path: PathBuf,
    w: usize,
    h: usize,
    tx: usize,
    ty: usize,
    /// The image as of the last written frame.
    prev: Vec<u8>,
    codec: Codec,
    threads: usize,
    offset: u64,
    frames: Vec<FrameEntry>,
    shapes: Vec<CursorShape>,
    clicks: Vec<Click>,
    last_cursor: Cursor,
    has_key: bool,
    key_bytes: u64,
    since_key_bytes: u64,
    since_key_pixels: u64,
    since_key_frames: u32,
    last_t: u64,
}

impl Writer {
    /// Creates the stream file (deleted again when the recording is dropped).
    pub fn create(path: &Path, w: usize, h: usize, codec: Codec) -> io::Result<Writer> {
        if w == 0 || h == 0 || w > u32::MAX as usize / 8 || h > u32::MAX as usize / 8 {
            return Err(bad("empty or oversized region"));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .attributes(FILE_ATTRIBUTE_TEMPORARY.0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
            .open(path)?;
        let mut out = BufWriter::with_capacity(4 << 20, file);
        let mut head = Vec::with_capacity(HEADER_LEN as usize);
        head.extend_from_slice(MAGIC);
        for v in [w as u32, h as u32, TILE as u32, 0] {
            head.extend_from_slice(&v.to_le_bytes());
        }
        out.write_all(&head)?;
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 16);
        Ok(Writer {
            out,
            path: path.to_path_buf(),
            w,
            h,
            tx: w.div_ceil(TILE),
            ty: h.div_ceil(TILE),
            prev: vec![0; w * h * 4],
            codec,
            threads,
            offset: HEADER_LEN,
            frames: Vec::new(),
            shapes: Vec::new(),
            clicks: Vec::new(),
            last_cursor: Cursor::default(),
            has_key: false,
            key_bytes: 0,
            since_key_bytes: 0,
            since_key_pixels: 0,
            since_key_frames: 0,
            last_t: 0,
        })
    }

    pub fn frames(&self) -> usize {
        self.frames.len()
    }

    pub fn bytes(&self) -> u64 {
        self.offset
    }

    /// Stores a cursor shape (once; identical shapes share an id) and returns its id.
    pub fn add_shape(&mut self, s: CursorShape) -> io::Result<u32> {
        if let Some(i) = self.shapes.iter().position(|o| *o == s) {
            return Ok(i as u32);
        }
        let id = self.shapes.len() as u32;
        let mut p = Vec::with_capacity(28 + s.data.len());
        for v in [id, s.kind, s.w, s.h, s.pitch] {
            p.extend_from_slice(&v.to_le_bytes());
        }
        p.extend_from_slice(&s.hot_x.to_le_bytes());
        p.extend_from_slice(&s.hot_y.to_le_bytes());
        p.extend_from_slice(&s.data);
        self.write_record(TAG_SHAPE, &p)?;
        self.shapes.push(s);
        Ok(id)
    }

    /// Adds a click (in time order: an earlier time is taken as the last one's).
    pub fn add_click(&mut self, mut c: Click) {
        if let Some(last) = self.clicks.last() {
            c.t_us = c.t_us.max(last.t_us);
        }
        self.clicks.push(c);
    }

    /// Adds a frame. `img` is the whole region (top-down BGRA, stride = width * 4). `hint`
    /// lists the rectangles outside which nothing changed since the last push (`None`:
    /// anything may have changed). Writes nothing when neither pixels nor cursor changed.
    pub fn push(&mut self, t_us: u64, img: &[u8], hint: Option<&[PixRect]>, cursor: Cursor, force_key: bool) -> io::Result<PushInfo> {
        assert_eq!(img.len(), self.w * self.h * 4, "frame size");
        let (w, h, tx, ty) = (self.w, self.h, self.tx, self.ty);
        let t = Instant::now();
        let mut dirty = vec![false; tx * ty];
        let mut key = !self.has_key || force_key;
        if key {
            dirty.fill(true);
        } else {
            let cand = hint.map(|rs| candidates(rs, w, h, tx, ty));
            let cand_tiles = cand.as_ref().map_or(tx * ty, |c| c.iter().filter(|&&c| c).count());
            let threads = if cand_tiles * TILE * TILE * 4 >= PAR_MIN_BYTES { self.threads } else { 1 };
            diff(img, &self.prev, w, h, tx, cand.as_deref(), &mut dirty, threads);
            if dirty.iter().any(|&d| d)
                && (dirty.iter().all(|&d| d)
                    || self.since_key_bytes >= KEY_RATIO * self.key_bytes.max(1)
                    || self.since_key_pixels >= KEY_PIXELS * (w * h) as u64
                    || self.since_key_frames >= KEY_FRAMES)
            {
                key = true;
                dirty.fill(true);
            }
        }
        let diff_us = t.elapsed().as_micros() as u32;
        let rects = tile_rects(&dirty, tx, ty, w, h);
        if rects.is_empty() && cursor == self.last_cursor {
            return Ok(PushInfo { diff_us, ..Default::default() });
        }

        let t = Instant::now();
        let raw: usize = rects.iter().map(|r| r.w * r.h * 4).sum();
        let threads = if raw >= PAR_MIN_BYTES { self.threads } else { 1 };
        let codec = self.codec;
        let encoded = par_map(&rects, threads, |r| encode_rect(codec, img, w, r));
        let encode_us = t.elapsed().as_micros() as u32;

        let t = Instant::now();
        let t_us = t_us.max(self.last_t);
        let size = FRAME_HEAD + encoded.iter().map(|(_, d)| RECT_HEAD + d.len()).sum::<usize>();
        let mut p = Vec::with_capacity(FRAME_HEAD + rects.len() * RECT_HEAD);
        p.extend_from_slice(&t_us.to_le_bytes());
        p.push(if key { FLAG_KEY } else { 0 } | if cursor.visible { FLAG_CURSOR_VISIBLE } else { 0 });
        p.extend_from_slice(&cursor.x.to_le_bytes());
        p.extend_from_slice(&cursor.y.to_le_bytes());
        p.extend_from_slice(&cursor.shape.to_le_bytes());
        p.extend_from_slice(&(rects.len() as u32).to_le_bytes());
        let offset = self.offset;
        self.out.write_all(&[TAG_FRAME])?;
        self.out.write_all(&(size as u32).to_le_bytes())?;
        self.out.write_all(&p)?;
        for (r, (c, d)) in rects.iter().zip(&encoded) {
            let mut rh = [0u8; RECT_HEAD];
            for (i, v) in [r.x, r.y, r.w, r.h].into_iter().enumerate() {
                rh[i * 4..i * 4 + 4].copy_from_slice(&(v as u32).to_le_bytes());
            }
            rh[16] = *c as u8;
            rh[17..21].copy_from_slice(&(d.len() as u32).to_le_bytes());
            self.out.write_all(&rh)?;
            self.out.write_all(d)?;
        }
        let len = 5 + size;
        self.offset += len as u64;
        if key {
            self.prev.copy_from_slice(img);
        } else {
            for r in &rects {
                for y in r.y..r.y + r.h {
                    let a = (y * w + r.x) * 4;
                    self.prev[a..a + r.w * 4].copy_from_slice(&img[a..a + r.w * 4]);
                }
            }
        }
        let write_us = t.elapsed().as_micros() as u32;

        if key {
            self.has_key = true;
            self.key_bytes = len as u64;
            self.since_key_bytes = 0;
            self.since_key_pixels = 0;
            self.since_key_frames = 0;
        } else if !rects.is_empty() {
            self.since_key_bytes += len as u64;
            self.since_key_pixels += (raw / 4) as u64;
            self.since_key_frames += 1;
        }
        self.last_t = t_us;
        self.last_cursor = cursor;
        self.frames.push(FrameEntry { t_us, offset, len: len as u32, key, rects: rects.len() as u32, cursor });
        Ok(PushInfo { written: true, key, rects: rects.len(), raw, bytes: len, diff_us, encode_us, write_us })
    }

    /// Ends the stream. `end_us` is the recording's length (the last frame lasts until then).
    pub fn finish(mut self, end_us: u64) -> io::Result<Recording> {
        self.out.flush()?;
        let file = self.out.into_inner().map_err(|e| e.into_error())?;
        let threads = self.threads;
        Ok(Recording {
            file,
            path: self.path,
            w: self.w,
            h: self.h,
            end_us: end_us.max(self.last_t),
            bytes: self.offset,
            frames: self.frames,
            shapes: self.shapes,
            clicks: self.clicks,
            scale: 1.0,
            threads,
        })
    }

    fn write_record(&mut self, tag: u8, payload: &[u8]) -> io::Result<()> {
        self.out.write_all(&[tag])?;
        self.out.write_all(&(payload.len() as u32).to_le_bytes())?;
        self.out.write_all(payload)?;
        self.offset += 5 + payload.len() as u64;
        Ok(())
    }
}

/// A finished recording: the index in memory, the pixels in the (temporary) file.
pub struct Recording {
    file: File,
    pub path: PathBuf,
    pub w: usize,
    pub h: usize,
    pub end_us: u64,
    pub bytes: u64,
    pub frames: Vec<FrameEntry>,
    pub shapes: Vec<CursorShape>,
    /// Button presses, in time order.
    pub clicks: Vec<Click>,
    /// DPI scale of the monitor it was recorded on (sizes the click highlights).
    pub scale: f32,
    threads: usize,
}

impl Recording {
    /// Index of the frame shown at time `t_us`.
    pub fn frame_at(&self, t_us: u64) -> usize {
        self.frames.partition_point(|f| f.t_us <= t_us).saturating_sub(1)
    }

    fn key_at_or_before(&self, i: usize) -> usize {
        (0..=i).rev().find(|&k| self.frames[k].key).unwrap_or(0)
    }

    fn read_at(&self, mut off: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let mut done = 0;
        while done < len {
            let n = self.file.seek_read(&mut buf[done..], off)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "recording truncated"));
            }
            done += n;
            off += n as u64;
        }
        Ok(buf)
    }
}

/// Plays a recording into a canvas (the region as top-down BGRA, without the cursor).
pub struct Player<R: std::ops::Deref<Target = Recording>> {
    rec: R,
    /// Decode threads (default: the recording's).
    threads: usize,
    pub canvas: Vec<u8>,
    pos: Option<usize>,
}

impl<R: std::ops::Deref<Target = Recording>> Player<R> {
    /// `rec`: `&Recording`, or an `Arc<Recording>` for a player that owns its share.
    pub fn new(rec: R) -> Player<R> {
        let canvas = vec![0; rec.w * rec.h * 4];
        let threads = rec.threads;
        Player { rec, threads, canvas, pos: None }
    }

    pub fn recording(&self) -> &Recording {
        &self.rec
    }

    /// Limits decoding to `n` threads (background work that must not compete with playback).
    pub fn set_threads(&mut self, n: usize) {
        self.threads = n.max(1);
    }

    pub fn pos(&self) -> Option<usize> {
        self.pos
    }

    /// Brings the canvas to frame `i` and returns the rectangles that changed. Moving
    /// forward applies only the frames in between; anything else starts at the nearest key
    /// frame at or before `i`.
    pub fn seek(&mut self, i: usize) -> io::Result<Vec<PixRect>> {
        let n = self.rec.frames.len();
        if n == 0 {
            return Ok(Vec::new());
        }
        let i = i.min(n - 1);
        if self.pos == Some(i) {
            return Ok(Vec::new());
        }
        let k = self.rec.key_at_or_before(i);
        let from = match self.pos {
            Some(p) if p < i && p >= k => p + 1,
            _ => k,
        };
        let mut changed = Vec::new();
        for f in from..=i {
            self.apply(f, &mut changed)?;
        }
        self.pos = Some(i);
        Ok(changed)
    }

    fn apply(&mut self, i: usize, changed: &mut Vec<PixRect>) -> io::Result<()> {
        let e = self.rec.frames[i];
        if e.rects == 0 {
            return Ok(());
        }
        let buf = self.rec.read_at(e.offset, e.len as usize)?;
        let mut rd = Rd { b: &buf, i: 0 };
        if rd.u8()? != TAG_FRAME {
            return Err(bad("not a frame record"));
        }
        let _len = rd.u32()?;
        rd.skip(FRAME_HEAD - 4)?;
        let n = rd.u32()? as usize;
        let mut rects = Vec::with_capacity(n);
        let (w, h) = (self.rec.w, self.rec.h);
        for _ in 0..n {
            let r = PixRect::new(rd.u32()? as usize, rd.u32()? as usize, rd.u32()? as usize, rd.u32()? as usize);
            if r.w == 0 || r.h == 0 || r.x + r.w > w || r.y + r.h > h {
                return Err(bad("rectangle outside the region"));
            }
            let codec = Codec::from_u8(rd.u8()?)?;
            let len = rd.u32()? as usize;
            rects.push((r, codec, rd.bytes(len)?));
        }
        let raw: usize = rects.iter().map(|(r, _, _)| r.w * r.h * 4).sum();
        let threads = if raw >= PAR_MIN_BYTES { self.threads } else { 1 };
        let decoded = par_map(&rects, threads, |(r, c, d)| decode_rect(*c, d, r.w, r.h));
        for ((r, _, _), px) in rects.iter().zip(decoded) {
            let px = px?;
            for y in 0..r.h {
                let a = ((r.y + y) * w + r.x) * 4;
                self.canvas[a..a + r.w * 4].copy_from_slice(&px[y * r.w * 4..(y + 1) * r.w * 4]);
            }
            changed.push(*r);
        }
        Ok(())
    }
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

struct Rd<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Rd<'a> {
    fn bytes(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let s = self.b.get(self.i..self.i + n).ok_or_else(|| bad("record truncated"))?;
        self.i += n;
        Ok(s)
    }
    fn skip(&mut self, n: usize) -> io::Result<()> {
        self.bytes(n).map(|_| ())
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.bytes(1)?[0])
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
}

/// Tiles touched by the hint rectangles.
fn candidates(rs: &[PixRect], w: usize, h: usize, tx: usize, ty: usize) -> Vec<bool> {
    let mut c = vec![false; tx * ty];
    for r in rs {
        let (x1, y1) = ((r.x + r.w).min(w), (r.y + r.h).min(h));
        if r.x >= x1 || r.y >= y1 {
            continue;
        }
        for ty_ in r.y / TILE..=(y1 - 1) / TILE {
            c[ty_ * tx + r.x / TILE..=ty_ * tx + (x1 - 1) / TILE].fill(true);
        }
    }
    c
}

/// Marks the tiles whose pixels differ between `img` and `prev` (only candidates, if given).
#[allow(clippy::too_many_arguments)]
fn diff(img: &[u8], prev: &[u8], w: usize, h: usize, tx: usize, cand: Option<&[bool]>, dirty: &mut [bool], threads: usize) {
    // Per tile row: each run of candidate tiles is compared one pixel row at a time as a whole
    // (one memcmp); only rows that differ are looked at tile by tile.
    let job = |ty0: usize, out: &mut [bool]| {
        for (j, row) in out.chunks_mut(tx).enumerate() {
            let tyi = ty0 + j;
            let (y0, y1) = (tyi * TILE, ((tyi + 1) * TILE).min(h));
            let mut s = 0;
            while s < tx {
                if cand.is_some_and(|c| !c[tyi * tx + s]) {
                    s += 1;
                    continue;
                }
                let mut e = s + 1;
                while e < tx && cand.is_none_or(|c| c[tyi * tx + e]) {
                    e += 1;
                }
                let (a0, a1) = (s * TILE * 4, (e * TILE).min(w) * 4);
                let mut left = e - s;
                for y in y0..y1 {
                    let base = y * w * 4;
                    if img[base + a0..base + a1] == prev[base + a0..base + a1] {
                        continue;
                    }
                    for (t, d) in row.iter_mut().enumerate().take(e).skip(s) {
                        if *d {
                            continue;
                        }
                        let (b0, b1) = (base + t * TILE * 4, base + ((t + 1) * TILE).min(w) * 4);
                        if img[b0..b1] != prev[b0..b1] {
                            *d = true;
                            left -= 1;
                        }
                    }
                    if left == 0 {
                        break;
                    }
                }
                s = e;
            }
        }
    };
    let ty = dirty.len() / tx;
    if threads <= 1 || ty < 2 {
        job(0, dirty);
        return;
    }
    let per = ty.div_ceil(threads);
    std::thread::scope(|s| {
        for (n, chunk) in dirty.chunks_mut(per * tx).enumerate() {
            let job = &job;
            s.spawn(move || job(n * per, chunk));
        }
    });
}

/// Merges dirty tiles into rectangles: runs along each tile row, joined with identical runs
/// below, at most `MAX_RECT_ROWS` tall.
fn tile_rects(dirty: &[bool], tx: usize, ty: usize, w: usize, h: usize) -> Vec<PixRect> {
    let max_rows = (MAX_RECT_ROWS / TILE).max(1);
    // (first tile column, end tile column, first tile row, tile rows)
    let mut open: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut out = Vec::new();
    let px = |(s, e, r0, n): (usize, usize, usize, usize)| {
        let (x, y) = (s * TILE, r0 * TILE);
        PixRect::new(x, y, (e * TILE).min(w) - x, ((r0 + n) * TILE).min(h) - y)
    };
    for tyi in 0..ty {
        let row = &dirty[tyi * tx..(tyi + 1) * tx];
        let mut next = Vec::new();
        let mut x = 0;
        while x < tx {
            if !row[x] {
                x += 1;
                continue;
            }
            let s = x;
            while x < tx && row[x] {
                x += 1;
            }
            match open.iter().position(|o| o.0 == s && o.1 == x && o.3 < max_rows) {
                Some(i) => {
                    let mut o = open.swap_remove(i);
                    o.3 += 1;
                    next.push(o);
                }
                None => next.push((s, x, tyi, 1)),
            }
        }
        out.extend(open.drain(..).map(px));
        open = next;
    }
    out.extend(open.into_iter().map(px));
    out
}

fn encode_rect(codec: Codec, img: &[u8], w: usize, r: &PixRect) -> (Codec, Vec<u8>) {
    let mut px = Vec::with_capacity(r.w * r.h * 4);
    for y in r.y..r.y + r.h {
        let a = (y * w + r.x) * 4;
        px.extend_from_slice(&img[a..a + r.w * 4]);
    }
    let qoi = |px: &[u8]| qoi::encode_to_vec(px, r.w as u32, r.h as u32).ok();
    let enc = match codec {
        Codec::Qoi => qoi(&px).map(|e| (Codec::Qoi, e)),
        Codec::Lz4 => Some((Codec::Lz4, lz4_flex::block::compress(&px))),
        Codec::Auto => {
            let l = lz4_flex::block::compress(&px);
            if l.len() * AUTO_LZ4_RATIO > px.len() {
                match qoi(&px) {
                    Some(q) if q.len() < l.len() => Some((Codec::Qoi, q)),
                    _ => Some((Codec::Lz4, l)),
                }
            } else {
                Some((Codec::Lz4, l))
            }
        }
        Codec::Raw => None,
    };
    match enc {
        Some((c, e)) if e.len() < px.len() => (c, e),
        _ => (Codec::Raw, px),
    }
}

fn decode_rect(codec: Codec, data: &[u8], w: usize, h: usize) -> io::Result<Vec<u8>> {
    let n = w * h * 4;
    let mut out = vec![0u8; n];
    match codec {
        Codec::Auto => return Err(bad("codec not stored")),
        Codec::Raw => {
            if data.len() != n {
                return Err(bad("raw rectangle size"));
            }
            out.copy_from_slice(data);
        }
        Codec::Qoi => {
            let hd = qoi::decode_to_buf(&mut out, data).map_err(|e| bad(&format!("qoi: {e}")))?;
            if hd.width as usize != w || hd.height as usize != h || hd.channels != qoi::Channels::Rgba {
                return Err(bad("qoi rectangle size"));
            }
        }
        Codec::Lz4 => {
            let k = lz4_flex::block::decompress_into(data, &mut out).map_err(|e| bad(&format!("lz4: {e}")))?;
            if k != n {
                return Err(bad("lz4 rectangle size"));
            }
        }
    }
    Ok(out)
}

/// Maps `f` over `items` on up to `threads` threads (the calling one included), in order.
pub(crate) fn par_map<T: Sync, R: Send>(items: &[T], threads: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let n = items.len();
    let workers = threads.min(n);
    if workers <= 1 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let work = || {
        let mut v = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= n {
                break v;
            }
            v.push((i, f(&items[i])));
        }
    };
    let parts: Vec<Vec<(usize, R)>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..workers - 1).map(|_| s.spawn(work)).collect();
        let mut parts = vec![work()];
        parts.extend(hs.into_iter().map(|h| h.join().expect("worker panicked")));
        parts
    });
    let mut out: Vec<Option<R>> = (0..n).map(|_| None).collect();
    for (i, r) in parts.into_iter().flatten() {
        out[i] = Some(r);
    }
    out.into_iter().map(|r| r.expect("every item mapped")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("clack-test-{}-{name}.clkr", std::process::id()))
    }

    /// Deterministic screen-like content: flat areas, some text-like noise.
    fn image(w: usize, h: usize, seed: u32) -> Vec<u8> {
        let mut v = vec![0u8; w * h * 4];
        let mut s = seed.wrapping_mul(2654435761).max(1);
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                let flat = ((x / 40 + y / 30) % 3) as u8 * 60 + 40;
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                let noise = if (x / 8 + y / 12) % 5 == 0 { (s & 0xff) as u8 } else { flat };
                v[o..o + 4].copy_from_slice(&[noise, flat, flat / 2, 255]);
            }
        }
        v
    }

    fn paint(img: &mut [u8], w: usize, r: PixRect, val: u8) {
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                let o = (y * w + x) * 4;
                img[o..o + 4].copy_from_slice(&[val, val.wrapping_add(1), val.wrapping_add(2), 255]);
            }
        }
    }

    fn round_trip(codec: Codec) {
        let (w, h) = (300, 170); // not a multiple of the tile size
        let path = tmp(codec.name());
        let mut wr = Writer::create(&path, w, h, codec).unwrap();
        let mut img = image(w, h, 7);
        let mut expect = Vec::new();
        let shape = wr.add_shape(CursorShape { kind: 2, w: 2, h: 2, pitch: 8, hot_x: 0, hot_y: 0, data: vec![1; 16] }).unwrap();
        assert_eq!(wr.add_shape(CursorShape { kind: 2, w: 2, h: 2, pitch: 8, hot_x: 0, hot_y: 0, data: vec![1; 16] }).unwrap(), shape);
        let mut t = 0;
        let mut cur = Cursor { x: 5, y: 6, visible: true, shape };
        // 0: first frame (key).
        assert!(wr.push(t, &img, None, cur, false).unwrap().key);
        expect.push(img.clone());
        // 1: a small change with an exact hint.
        let r = PixRect::new(33, 40, 10, 5);
        paint(&mut img, w, r, 200);
        t += 33_000;
        let i = wr.push(t, &img, Some(&[r]), cur, false).unwrap();
        assert!(i.written && !i.key && i.rects == 1);
        expect.push(img.clone());
        // Nothing changed: no frame.
        assert!(!wr.push(t + 1, &img, None, cur, false).unwrap().written);
        // 2: cursor only.
        cur.x += 3;
        let i = wr.push(t + 2, &img, Some(&[]), cur, false).unwrap();
        assert!(i.written && i.rects == 0);
        expect.push(img.clone());
        // 3..: changes in the bottom-right edge tiles, without a hint.
        for k in 0..40u8 {
            paint(&mut img, w, PixRect::new(280 - k as usize, 150, 20, 20), k);
            t += 10_000;
            assert!(wr.push(t, &img, None, cur, false).unwrap().written);
            expect.push(img.clone());
        }
        // Whole image changes: becomes a key frame by itself.
        let img2: Vec<u8> = img.iter().map(|b| b ^ 0x55).collect();
        assert!(wr.push(t + 1, &img2, None, cur, false).unwrap().key);
        expect.push(img2);
        let rec = wr.finish(t + 50_000).unwrap();
        assert_eq!(rec.frames.len(), expect.len());
        assert_eq!(rec.shapes.len(), 1);
        assert!(rec.frames.windows(2).all(|f| f[0].t_us <= f[1].t_us));

        // Forward playback.
        let mut p = Player::new(&rec);
        for (i, e) in expect.iter().enumerate() {
            p.seek(i).unwrap();
            assert!(p.canvas == *e, "forward frame {i}");
        }
        // Random seeks.
        for &i in &[5usize, 1, 30, 2, 43, 0, 17] {
            let i = i.min(expect.len() - 1);
            p.seek(i).unwrap();
            assert!(p.canvas == expect[i], "seek frame {i}");
        }
        assert_eq!(rec.frame_at(0), 0);
        assert_eq!(rec.frame_at(u64::MAX), expect.len() - 1);
        drop(p);
        drop(rec);
        assert!(!path.exists(), "temp file deleted on close");
    }

    #[test]
    fn round_trip_qoi() {
        round_trip(Codec::Qoi);
    }

    #[test]
    fn round_trip_lz4() {
        round_trip(Codec::Lz4);
    }

    #[test]
    fn round_trip_auto() {
        round_trip(Codec::Auto);
    }

    #[test]
    fn periodic_key_frames() {
        let (w, h) = (128, 64);
        let path = tmp("keys");
        let mut wr = Writer::create(&path, w, h, Codec::Lz4).unwrap();
        let mut img = image(w, h, 3);
        wr.push(0, &img, None, Cursor::default(), false).unwrap();
        let mut keys = 0;
        for k in 0..200u32 {
            paint(&mut img, w, PixRect::new((k as usize * 7) % 100, 10, 20, 20), k as u8);
            if wr.push(k as u64 + 1, &img, None, Cursor::default(), false).unwrap().key {
                keys += 1;
            }
        }
        assert!(keys > 0, "deltas eventually force a key frame");
        let rec = wr.finish(1000).unwrap();
        let mut p = Player::new(&rec);
        p.seek(rec.frames.len() - 1).unwrap();
        assert!(p.canvas == img);
    }

    #[test]
    fn rects_merge_runs() {
        // 4×3 tiles; a 2-wide run on rows 0 and 1 merges; row 2 has two runs.
        let d = [
            false, true, true, false, //
            false, true, true, false, //
            true, false, true, true,
        ];
        let r = tile_rects(&d, 4, 3, 4 * TILE, 3 * TILE - 5);
        assert!(r.contains(&PixRect::new(TILE, 0, 2 * TILE, 2 * TILE)));
        assert!(r.contains(&PixRect::new(0, 2 * TILE, TILE, TILE - 5)));
        assert!(r.contains(&PixRect::new(2 * TILE, 2 * TILE, 2 * TILE, TILE - 5)));
        assert_eq!(r.len(), 3);
    }
}
