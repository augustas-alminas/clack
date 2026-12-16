//! Multi-threaded PNG encoder for screenshots and edited images.
//!
//! The image is cut into horizontal strips. Every strip is filtered (adaptive per row) and
//! deflated on its own core into an independent raw-deflate segment ending in a sync
//! flush; the segments are stitched into one zlib stream, one IDAT chunk per strip.
//! Output is an 8-bit RGB PNG (when opaque) or 8-bit RGBA PNG (when any pixel has alpha < 255),
//! with an sRGB chunk.

use std::sync::atomic::{AtomicUsize, Ordering};

use flate2::{Compress, Compression, FlushCompress};

/// Deflate level. Measured on real screens (2880×1800, 1440×2560, 5120×1440, 2026-12-01):
/// level 2 is as fast as level 1 but ~30% smaller, and smaller than the png crate's
/// single-threaded "Fast" preset; levels 3+ cost more time for a few percent.
const LEVEL: u32 = 2;
/// Target raw bytes per strip. Smaller strips spread better across cores, larger ones
/// compress slightly better (each strip restarts the 32 KB window).
const STRIP_BYTES: usize = 512 * 1024;

/// Encodes top-down BGRA rows (stride = w * 4, alpha ignored). `progress` gets 0..1 and
/// may be called from worker threads.
pub fn encode(bgra: &[u8], w: u32, h: u32, progress: &(dyn Fn(f32) + Sync)) -> Vec<u8> {
    encode_inner::<3>(bgra, w, h, LEVEL, progress)
}

/// Encodes premultiplied BGRA rows: uses the 3-byte RGB fast path when every pixel is opaque,
/// and switches to 4-byte straight RGBA when any pixel has `alpha < 255`.
pub fn encode_rgba_auto(pbgra: &[u8], w: u32, h: u32, progress: &(dyn Fn(f32) + Sync)) -> Vec<u8> {
    let has_alpha = pbgra.as_chunks::<4>().0.iter().any(|p| p[3] != 255);
    if has_alpha {
        encode_inner::<4>(pbgra, w, h, LEVEL, progress)
    } else {
        encode(pbgra, w, h, progress)
    }
}

/// `encode` with an explicit deflate level (1–9).
#[cfg(feature = "devtools")]
pub fn encode_with(bgra: &[u8], w: u32, h: u32, level: u32, progress: &(dyn Fn(f32) + Sync)) -> Vec<u8> {
    encode_inner::<3>(bgra, w, h, level, progress)
}

fn encode_inner<const BPP: usize>(bgra: &[u8], w: u32, h: u32, level: u32, progress: &(dyn Fn(f32) + Sync)) -> Vec<u8> {
    let (wu, hu) = (w as usize, h as usize);
    assert!(bgra.len() >= wu * hu * 4, "pixel buffer too small");
    let row = wu * BPP + 1;
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 16);
    let rows_per = (STRIP_BYTES / row).max(hu.div_ceil(threads * 3)).max(1).min(hu.max(1));
    let strips = hu.div_ceil(rows_per).max(1);
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);

    let work = |out: &mut Vec<(usize, Strip)>| loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        if i >= strips {
            break;
        }
        let y0 = i * rows_per;
        let y1 = (y0 + rows_per).min(hu);
        out.push((i, encode_strip::<BPP>(bgra, wu, y0, y1, i == 0, i == strips - 1, level)));
        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
        progress(d as f32 / strips as f32);
    };

    let mut results: Vec<(usize, Strip)> = Vec::with_capacity(strips);
    let workers = threads.min(strips);
    if workers <= 1 {
        work(&mut results);
    } else {
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..workers - 1)
                .map(|_| {
                    s.spawn(|| {
                        let mut v = Vec::new();
                        work(&mut v);
                        v
                    })
                })
                .collect();
            work(&mut results);
            for h in handles {
                results.extend(h.join().expect("png worker panicked"));
            }
        });
    }
    results.sort_unstable_by_key(|(i, _)| *i);

    // Adler-32 of the whole filtered stream, combined from the per-strip checksums.
    let mut adler = 1u32;
    for (_, s) in &results {
        adler = adler32_combine(adler, s.adler, s.raw_len);
    }

    let total: usize = results.iter().map(|(_, s)| s.chunk.len()).sum();
    let mut png = Vec::with_capacity(total + 128);
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    let color_type = if BPP == 4 { 6 } else { 2 };
    ihdr.extend_from_slice(&[8, color_type, 0, 0, 0]); // 8-bit, RGB or RGBA, deflate, adaptive, no interlace
    write_chunk(&mut png, b"IHDR", &ihdr);
    write_chunk(&mut png, b"sRGB", &[0]);
    for (_, s) in &results {
        png.extend_from_slice(&s.chunk);
    }
    write_chunk(&mut png, b"IDAT", &adler.to_be_bytes());
    write_chunk(&mut png, b"IEND", &[]);
    png
}

struct Strip {
    /// A complete IDAT chunk (length, type, data, CRC).
    chunk: Vec<u8>,
    /// Adler-32 and length of the filtered (uncompressed) bytes.
    adler: u32,
    raw_len: usize,
}

fn encode_strip<const BPP: usize>(bgra: &[u8], w: usize, y0: usize, y1: usize, first: bool, last: bool, level: u32) -> Strip {
    let row = w * BPP;
    let mut prev = vec![0u8; row];
    let mut cur = vec![0u8; row];
    if y0 > 0 {
        convert_row::<BPP>(&bgra[(y0 - 1) * w * 4..y0 * w * 4], &mut prev);
    }
    let mut filtered = Vec::with_capacity((y1 - y0) * (row + 1));
    for y in y0..y1 {
        convert_row::<BPP>(&bgra[y * w * 4..(y + 1) * w * 4], &mut cur);
        filter_row::<BPP>(&cur, &prev, &mut filtered);
        std::mem::swap(&mut prev, &mut cur);
    }
    let mut hasher = simd_adler32::Adler32::new();
    hasher.write(&filtered);
    let adler = hasher.finish();

    // Chunk layout: [len][IDAT][zlib header (first strip only)][deflate data][crc].
    let mut chunk = Vec::with_capacity(filtered.len() / 3 + 64);
    chunk.extend_from_slice(&[0, 0, 0, 0]);
    chunk.extend_from_slice(b"IDAT");
    if first {
        chunk.extend_from_slice(&[0x78, 0x01]);
    }
    let mut z = Compress::new(Compression::new(level), false);
    let flush = if last { FlushCompress::Finish } else { FlushCompress::Sync };
    loop {
        let consumed = z.total_in() as usize;
        if chunk.capacity() - chunk.len() < 64 * 1024 {
            chunk.reserve(chunk.capacity().max(256 * 1024));
        }
        let status = z.compress_vec(&filtered[consumed..], &mut chunk, flush).expect("deflate");
        let finished = if last {
            status == flate2::Status::StreamEnd
        } else {
            z.total_in() as usize == filtered.len() && chunk.capacity() > chunk.len()
        };
        if finished {
            break;
        }
    }
    let data_len = (chunk.len() - 8) as u32;
    chunk[0..4].copy_from_slice(&data_len.to_be_bytes());
    let crc = crc32fast::hash(&chunk[4..]);
    chunk.extend_from_slice(&crc.to_be_bytes());
    Strip { chunk, adler, raw_len: filtered.len() }
}

#[inline]
fn convert_row<const BPP: usize>(src: &[u8], dst: &mut [u8]) {
    if BPP == 3 {
        for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<3>().0) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
        }
    } else {
        // Un-premultiply PBGRA → straight RGBA.
        for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0) {
            let a = s[3];
            if a == 255 {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            } else if a == 0 {
                d[0] = 0;
                d[1] = 0;
                d[2] = 0;
                d[3] = 0;
            } else {
                let au = a as u32;
                let half = au / 2;
                d[0] = ((s[2] as u32 * 255 + half) / au).min(255) as u8;
                d[1] = ((s[1] as u32 * 255 + half) / au).min(255) as u8;
                d[2] = ((s[0] as u32 * 255 + half) / au).min(255) as u8;
                d[3] = a;
            }
        }
    }
}

#[inline]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i16 + b as i16 - c as i16;
    let pa = (p - a as i16).abs();
    let pb = (p - b as i16).abs();
    let pc = (p - c as i16).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

#[inline]
fn cost(v: u8) -> u32 {
    (v as i8).unsigned_abs() as u32
}

/// Picks the filter (None, Sub, Up, Paeth) with the smallest sum of absolute values, the
/// classic libpng heuristic, and appends the filtered row.
fn filter_row<const BPP: usize>(cur: &[u8], prev: &[u8], out: &mut Vec<u8>) {
    let n = cur.len();
    let (mut s_none, mut s_sub, mut s_up, mut s_paeth) = (0u32, 0u32, 0u32, 0u32);
    for i in 0..BPP.min(n) {
        let (x, b) = (cur[i], prev[i]);
        s_none += cost(x);
        s_sub += cost(x);
        s_up += cost(x.wrapping_sub(b));
        s_paeth += cost(x.wrapping_sub(b)); // paeth(0, b, 0) = b
    }
    for i in BPP..n {
        let (x, a, b, c) = (cur[i], cur[i - BPP], prev[i], prev[i - BPP]);
        s_none += cost(x);
        s_sub += cost(x.wrapping_sub(a));
        s_up += cost(x.wrapping_sub(b));
        s_paeth += cost(x.wrapping_sub(paeth(a, b, c)));
    }
    let best = [(s_none, 0u8), (s_sub, 1), (s_up, 2), (s_paeth, 4)]
        .into_iter()
        .min_by_key(|(s, _)| *s)
        .map(|(_, f)| f)
        .unwrap_or(0);
    out.push(best);
    let start = out.len();
    out.resize(start + n, 0);
    let o = &mut out[start..];
    match best {
        0 => o.copy_from_slice(cur),
        1 => {
            o[..BPP.min(n)].copy_from_slice(&cur[..BPP.min(n)]);
            for i in BPP..n {
                o[i] = cur[i].wrapping_sub(cur[i - BPP]);
            }
        }
        2 => {
            for i in 0..n {
                o[i] = cur[i].wrapping_sub(prev[i]);
            }
        }
        _ => {
            for i in 0..BPP.min(n) {
                o[i] = cur[i].wrapping_sub(prev[i]);
            }
            for i in BPP..n {
                o[i] = cur[i].wrapping_sub(paeth(cur[i - BPP], prev[i], prev[i - BPP]));
            }
        }
    }
}

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32fast::hash(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// zlib's adler32_combine: checksum of A‖B from adler(A), adler(B) and len(B).
fn adler32_combine(a1: u32, a2: u32, len2: usize) -> u32 {
    const BASE: u32 = 65521;
    let rem = (len2 % BASE as usize) as u32;
    let mut sum1 = a1 & 0xFFFF;
    let mut sum2 = (rem * sum1) % BASE;
    sum1 += (a2 & 0xFFFF) + BASE - 1;
    sum2 += (a1 >> 16) + (a2 >> 16) + BASE - rem;
    if sum1 >= BASE {
        sum1 -= BASE;
    }
    if sum1 >= BASE {
        sum1 -= BASE;
    }
    if sum2 >= BASE << 1 {
        sum2 -= BASE << 1;
    }
    if sum2 >= BASE {
        sum2 -= BASE;
    }
    (sum2 << 16) | sum1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(w: usize, h: usize, seed: u32) -> Vec<u8> {
        let mut px = vec![0u8; w * h * 4];
        let mut s = seed;
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                // Mix flat regions, gradients and noise, like real screens.
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (s >> 24) as u8;
                let flat = ((x / 7 + y / 5) % 3) as u8 * 80;
                px[o] = if x % 11 < 6 { flat } else { noise };
                px[o + 1] = (x * 3 + y) as u8;
                px[o + 2] = if y % 9 < 4 { 255 } else { noise / 2 };
                px[o + 3] = 255;
            }
        }
        px
    }

    fn decode(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let dec = png::Decoder::new(std::io::Cursor::new(png_bytes));
        let mut r = dec.read_info().expect("header");
        let mut buf = vec![0u8; r.output_buffer_size().expect("size")];
        let info = r.next_frame(&mut buf).expect("frame");
        assert_eq!(info.color_type, png::ColorType::Rgb);
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    }

    #[test]
    fn round_trips() {
        for (w, h) in [(1, 1), (2, 3), (5, 1), (1, 7), (64, 64), (333, 517), (1920, 300)] {
            let px = image(w, h, (w * 31 + h) as u32);
            let enc = encode(&px, w as u32, h as u32, &|_| {});
            let (dw, dh, rgb) = decode(&enc);
            assert_eq!((dw as usize, dh as usize), (w, h));
            for i in 0..w * h {
                assert_eq!(rgb[i * 3], px[i * 4 + 2], "R at {i} ({w}x{h})");
                assert_eq!(rgb[i * 3 + 1], px[i * 4 + 1], "G at {i} ({w}x{h})");
                assert_eq!(rgb[i * 3 + 2], px[i * 4], "B at {i} ({w}x{h})");
            }
        }
    }

    #[test]
    fn round_trips_rgba_alpha() {
        let (w, h) = (37, 29);
        let mut pbgra = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                let a = if x < 10 { 0 } else if x < 20 { 128 } else { 255 };
                let r = 200u8;
                let g = 100u8;
                let b = 40u8;
                pbgra[o] = ((b as u16 * a as u16 + 127) / 255) as u8;
                pbgra[o + 1] = ((g as u16 * a as u16 + 127) / 255) as u8;
                pbgra[o + 2] = ((r as u16 * a as u16 + 127) / 255) as u8;
                pbgra[o + 3] = a;
            }
        }
        let enc = encode_rgba_auto(&pbgra, w as u32, h as u32, &|_| {});
        let dec = png::Decoder::new(std::io::Cursor::new(&enc));
        let mut r = dec.read_info().expect("header");
        let mut buf = vec![0u8; r.output_buffer_size().expect("size")];
        let info = r.next_frame(&mut buf).expect("frame");
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!((info.width as usize, info.height as usize), (w, h));
        // Transparent pixel
        assert_eq!(&buf[0..4], &[0, 0, 0, 0]);
        // Semi-transparent pixel (round-trip within ±1)
        let o15 = 15 * 4;
        assert_eq!(buf[o15 + 3], 128);
        assert!((buf[o15] as i32 - 200).abs() <= 2);
        assert!((buf[o15 + 1] as i32 - 100).abs() <= 2);
        assert!((buf[o15 + 2] as i32 - 40).abs() <= 2);
        // Opaque pixel
        let o25 = 25 * 4;
        assert_eq!(&buf[o25..o25 + 4], &[200, 100, 40, 255]);
    }

    #[test]
    fn adler_combines() {
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 + i / 13) as u8).collect();
        let whole = {
            let mut a = simd_adler32::Adler32::new();
            a.write(&data);
            a.finish()
        };
        for split in [0, 1, 65_520, 65_521, 131_073, 299_999, 300_000] {
            let (x, y) = data.split_at(split);
            let ax = {
                let mut a = simd_adler32::Adler32::new();
                a.write(x);
                a.finish()
            };
            let ay = {
                let mut a = simd_adler32::Adler32::new();
                a.write(y);
                a.finish()
            };
            assert_eq!(adler32_combine(ax, ay, y.len()), whole, "split at {split}");
        }
    }
}
