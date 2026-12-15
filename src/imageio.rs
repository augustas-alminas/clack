//! Native Windows image I/O (WIC decode for PNG/JPG/BMP/WebP/GIF/TIFF with EXIF orientation,
//! WIC high-quality JPG encode) and fast CPU pixel operations in canonical premultiplied BGRA
//! (`PBGRA`), matching Direct2D's `D2D1_ALPHA_MODE_PREMULTIPLIED` with zero conversion on upload
//! or readback.

use std::path::Path;

use windows::core::{w, Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{GlobalFree, GENERIC_READ, HGLOBAL};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, GetHGlobalFromStream, PROPBAG2, PROPVARIANT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IStream, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Variant::VARIANT;

use crate::util::{wide, Color};

/// Maximum image dimension accepted from disk, clipboard or resize (defends against bombs).
pub const MAX_DIM: u32 = 16_384;
/// Fixed high JPEG quality for everyday sharing.
pub const JPG_QUALITY: f32 = 0.92;

/// Canonical image buffer: top-down premultiplied BGRA (`pixels.len() == w * h * 4`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageBuf {
    pub w: u32,
    pub h: u32,
    pub pixels: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MirrorAxis {
    Vertical,
    Horizontal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MirrorDir {
    /// Left → Right (Vertical) or Top → Bottom (Horizontal).
    Forward,
    /// Right → Left (Vertical) or Bottom → Top (Horizontal).
    Reverse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MirrorMode {
    /// Overwrite the opposite side, keeping original image dimensions.
    Replace,
    /// Mirror the chosen side outward, resizing the canvas to `2 × side`.
    Extend,
}

impl ImageBuf {
    pub fn from_pbgra(w: u32, h: u32, pixels: Vec<u8>) -> Self {
        debug_assert_eq!(pixels.len(), (w as usize) * (h as usize) * 4);
        Self { w, h, pixels }
    }

    pub fn new_filled(w: u32, h: u32, c: Color) -> Self {
        let p = color_to_pbgra(c);
        let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
        if p != [0, 0, 0, 0] {
            for dst in pixels.as_chunks_mut::<4>().0 {
                *dst = p;
            }
        }
        Self { w, h, pixels }
    }

    pub fn byte_len(&self) -> usize {
        self.pixels.len()
    }

    /// Straight (un-premultiplied) RGBA at `(x, y)` for the eyedropper.
    pub fn pixel_straight(&self, x: u32, y: u32) -> (u8, u8, u8, u8) {
        if x >= self.w || y >= self.h {
            return (0, 0, 0, 0);
        }
        let o = ((y as usize) * (self.w as usize) + x as usize) * 4;
        let [b, g, r, a] = [self.pixels[o], self.pixels[o + 1], self.pixels[o + 2], self.pixels[o + 3]];
        if a == 255 {
            (r, g, b, 255)
        } else if a == 0 {
            (0, 0, 0, 0)
        } else {
            let un = |c: u8| ((c as u32 * 255 + (a as u32 / 2)) / a as u32).min(255) as u8;
            (un(r), un(g), un(b), a)
        }
    }

    pub fn flip_h(&self) -> Self {
        let (w, h) = (self.w as usize, self.h as usize);
        let mut out = vec![0u8; self.pixels.len()];
        let row = w * 4;
        for y in 0..h {
            let src = &self.pixels[y * row..(y + 1) * row];
            let dst = &mut out[y * row..(y + 1) * row];
            for x in 0..w {
                let s = (w - 1 - x) * 4;
                let d = x * 4;
                dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
            }
        }
        Self { w: self.w, h: self.h, pixels: out }
    }

    pub fn flip_v(&self) -> Self {
        let (w, h) = (self.w as usize, self.h as usize);
        let mut out = vec![0u8; self.pixels.len()];
        let row = w * 4;
        for y in 0..h {
            let src = &self.pixels[(h - 1 - y) * row..(h - y) * row];
            out[y * row..(y + 1) * row].copy_from_slice(src);
        }
        Self { w: self.w, h: self.h, pixels: out }
    }

    /// 90° clockwise: `(x, y) -> (h - 1 - y, x)`.
    pub fn rotate_cw(&self) -> Self {
        let (w, h) = (self.w as usize, self.h as usize);
        let mut out = vec![0u8; self.pixels.len()];
        for y in 0..h {
            let nx = h - 1 - y;
            for x in 0..w {
                let s = (y * w + x) * 4;
                let d = (x * h + nx) * 4;
                out[d..d + 4].copy_from_slice(&self.pixels[s..s + 4]);
            }
        }
        Self { w: self.h, h: self.w, pixels: out }
    }

    /// 90° counter-clockwise: `(x, y) -> (y, w - 1 - x)`.
    pub fn rotate_ccw(&self) -> Self {
        let (w, h) = (self.w as usize, self.h as usize);
        let mut out = vec![0u8; self.pixels.len()];
        for y in 0..h {
            for x in 0..w {
                let ny = w - 1 - x;
                let s = (y * w + x) * 4;
                let d = (ny * h + y) * 4;
                out[d..d + 4].copy_from_slice(&self.pixels[s..s + 4]);
            }
        }
        Self { w: self.h, h: self.w, pixels: out }
    }

    /// Crops or expands to `[x0..x1, y0..y1]` (coordinates may extend past `0..w, 0..h`).
    pub fn crop_or_expand(&self, x0: i32, y0: i32, x1: i32, y1: i32, fill: Color) -> Self {
        let nw = (x1 - x0).clamp(1, MAX_DIM as i32) as u32;
        let nh = (y1 - y0).clamp(1, MAX_DIM as i32) as u32;
        let mut out = Self::new_filled(nw, nh, fill);
        let sx0 = x0.max(0);
        let sy0 = y0.max(0);
        let sx1 = (x0 + nw as i32).min(self.w as i32);
        let sy1 = (y0 + nh as i32).min(self.h as i32);
        if sx0 < sx1 && sy0 < sy1 {
            let cw = (sx1 - sx0) as usize * 4;
            let dx = (sx0 - x0) as usize * 4;
            for y in sy0..sy1 {
                let s = ((y as usize) * (self.w as usize) + sx0 as usize) * 4;
                let d = ((y - y0) as usize * nw as usize) * 4 + dx;
                out.pixels[d..d + cw].copy_from_slice(&self.pixels[s..s + cw]);
            }
        }
        out
    }

    /// Split-axis mirror: copies one side of the axis (`pos`) mirrored onto the other side
    /// (`Replace` keeps dimensions; `Extend` creates a symmetric `2 × side` canvas).
    pub fn split_mirror(&self, axis: MirrorAxis, pos: i32, dir: MirrorDir, mode: MirrorMode) -> Self {
        let (w, h) = (self.w as i32, self.h as i32);
        match (axis, mode) {
            (MirrorAxis::Vertical, MirrorMode::Replace) => {
                let p = pos.clamp(0, w);
                let mut out = self.clone();
                let row = self.w as usize * 4;
                for y in 0..self.h as usize {
                    let src = &self.pixels[y * row..(y + 1) * row];
                    let dst = &mut out.pixels[y * row..(y + 1) * row];
                    match dir {
                        MirrorDir::Forward => {
                            for x in p..w {
                                let sx = 2 * p - 1 - x;
                                if sx >= 0 && sx < w {
                                    let s = sx as usize * 4;
                                    let d = x as usize * 4;
                                    dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
                                }
                            }
                        }
                        MirrorDir::Reverse => {
                            for x in 0..p {
                                let sx = 2 * p - 1 - x;
                                if sx >= 0 && sx < w {
                                    let s = sx as usize * 4;
                                    let d = x as usize * 4;
                                    dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
                                }
                            }
                        }
                    }
                }
                out
            }
            (MirrorAxis::Vertical, MirrorMode::Extend) => {
                let sw = match dir {
                    MirrorDir::Forward => pos.clamp(1, w),
                    MirrorDir::Reverse => (w - pos).clamp(1, w),
                };
                let nw = ((sw as u32) * 2).min(MAX_DIM);
                let half = (nw / 2) as usize;
                let mut out = vec![0u8; nw as usize * self.h as usize * 4];
                let srow = self.w as usize * 4;
                let drow = nw as usize * 4;
                for y in 0..self.h as usize {
                    let src = &self.pixels[y * srow..(y + 1) * srow];
                    let dst = &mut out[y * drow..(y + 1) * drow];
                    match dir {
                        MirrorDir::Forward => {
                            dst[..half * 4].copy_from_slice(&src[..half * 4]);
                            for x in 0..half {
                                let s = (half - 1 - x) * 4;
                                let d = (half + x) * 4;
                                dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
                            }
                        }
                        MirrorDir::Reverse => {
                            let start = self.w as usize - half;
                            for x in 0..half {
                                let s = (self.w as usize - 1 - x) * 4;
                                let d = x * 4;
                                dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
                            }
                            dst[half * 4..half * 8].copy_from_slice(&src[start * 4..self.w as usize * 4]);
                        }
                    }
                }
                Self { w: nw, h: self.h, pixels: out }
            }
            (MirrorAxis::Horizontal, MirrorMode::Replace) => {
                let p = pos.clamp(0, h);
                let mut out = self.clone();
                let row = self.w as usize * 4;
                match dir {
                    MirrorDir::Forward => {
                        for y in p..h {
                            let sy = 2 * p - 1 - y;
                            if sy >= 0 && sy < h {
                                let s = sy as usize * row;
                                let d = y as usize * row;
                                out.pixels[d..d + row].copy_from_slice(&self.pixels[s..s + row]);
                            }
                        }
                    }
                    MirrorDir::Reverse => {
                        for y in 0..p {
                            let sy = 2 * p - 1 - y;
                            if sy >= 0 && sy < h {
                                let s = sy as usize * row;
                                let d = y as usize * row;
                                out.pixels[d..d + row].copy_from_slice(&self.pixels[s..s + row]);
                            }
                        }
                    }
                }
                out
            }
            (MirrorAxis::Horizontal, MirrorMode::Extend) => {
                let sh = match dir {
                    MirrorDir::Forward => pos.clamp(1, h),
                    MirrorDir::Reverse => (h - pos).clamp(1, h),
                };
                let nh = ((sh as u32) * 2).min(MAX_DIM);
                let half = (nh / 2) as usize;
                let row = self.w as usize * 4;
                let mut out = vec![0u8; nh as usize * row];
                match dir {
                    MirrorDir::Forward => {
                        out[..half * row].copy_from_slice(&self.pixels[..half * row]);
                        for y in 0..half {
                            let s = (half - 1 - y) * row;
                            let d = (half + y) * row;
                            out[d..d + row].copy_from_slice(&self.pixels[s..s + row]);
                        }
                    }
                    MirrorDir::Reverse => {
                        let start = self.h as usize - half;
                        for y in 0..half {
                            let s = (self.h as usize - 1 - y) * row;
                            let d = y * row;
                            out[d..d + row].copy_from_slice(&self.pixels[s..s + row]);
                        }
                        out[half * row..half * 2 * row].copy_from_slice(&self.pixels[start * row..self.h as usize * row]);
                    }
                }
                Self { w: self.w, h: nh, pixels: out }
            }
        }
    }

    /// Extracts `[x..x+w, y..y+h]` clamped to image bounds.
    pub fn extract_region(&self, x: i32, y: i32, w: u32, h: u32) -> Self {
        self.crop_or_expand(x, y, x + w as i32, y + h as i32, Color::hexa(0, 0.0))
    }

    /// Replaces `[x..x+w, y..y+h]` with `fill`.
    pub fn clear_region(&self, x: i32, y: i32, w: u32, h: u32, fill: Color) -> Self {
        let mut out = self.clone();
        let p = color_to_pbgra(fill);
        let x0 = x.max(0).min(self.w as i32) as usize;
        let y0 = y.max(0).min(self.h as i32) as usize;
        let x1 = (x + w as i32).max(0).min(self.w as i32) as usize;
        let y1 = (y + h as i32).max(0).min(self.h as i32) as usize;
        for row_y in y0..y1 {
            let base = row_y * self.w as usize;
            for col_x in x0..x1 {
                let o = (base + col_x) * 4;
                out.pixels[o..o + 4].copy_from_slice(&p);
            }
        }
        out
    }

    /// Alpha-over composites `patch` at `(dx, dy)` (with optional scaling to `dw × dh`).
    pub fn stamp_over(&self, patch: &ImageBuf, dx: i32, dy: i32, dw: u32, dh: u32) -> Self {
        let mut out = self.clone();
        if dw == 0 || dh == 0 || patch.w == 0 || patch.h == 0 {
            return out;
        }
        let x0 = dx.max(0);
        let y0 = dy.max(0);
        let x1 = (dx + dw as i32).min(self.w as i32);
        let y1 = (dy + dh as i32).min(self.h as i32);
        if x0 >= x1 || y0 >= y1 {
            return out;
        }
        let exact = dw == patch.w && dh == patch.h;
        for y in y0..y1 {
            let py_f = ((y - dy) as f32 + 0.5) * (patch.h as f32 / dh as f32) - 0.5;
            for x in x0..x1 {
                let sp = if exact {
                    let o = ((y - dy) as usize * patch.w as usize + (x - dx) as usize) * 4;
                    [patch.pixels[o], patch.pixels[o + 1], patch.pixels[o + 2], patch.pixels[o + 3]]
                } else {
                    let px_f = ((x - dx) as f32 + 0.5) * (patch.w as f32 / dw as f32) - 0.5;
                    sample_bilinear(patch, px_f, py_f)
                };
                let sa = sp[3];
                if sa == 0 {
                    continue;
                }
                let d = (y as usize * self.w as usize + x as usize) * 4;
                if sa == 255 {
                    out.pixels[d..d + 4].copy_from_slice(&sp);
                } else {
                    let inv = 255 - sa as u16;
                    for (c, &s) in sp.iter().enumerate() {
                        let v = s as u16 + (out.pixels[d + c] as u16 * inv + 127) / 255;
                        out.pixels[d + c] = v.min(255) as u8;
                    }
                }
            }
        }
        out
    }

    /// CPU bilinear resize (used in tests and headless fallbacks; live editor uses GPU cubic).
    pub fn resize_bilinear(&self, nw: u32, nh: u32) -> Self {
        let nw = nw.clamp(1, MAX_DIM);
        let nh = nh.clamp(1, MAX_DIM);
        if nw == self.w && nh == self.h {
            return self.clone();
        }
        let mut out = vec![0u8; nw as usize * nh as usize * 4];
        let sx = self.w as f32 / nw as f32;
        let sy = self.h as f32 / nh as f32;
        for y in 0..nh {
            let py = (y as f32 + 0.5) * sy - 0.5;
            for x in 0..nw {
                let px = (x as f32 + 0.5) * sx - 0.5;
                let c = sample_bilinear(self, px, py);
                let o = (y as usize * nw as usize + x as usize) * 4;
                out[o..o + 4].copy_from_slice(&c);
            }
        }
        Self { w: nw, h: nh, pixels: out }
    }
}

fn sample_bilinear(img: &ImageBuf, fx: f32, fy: f32) -> [u8; 4] {
    let x0 = (fx.floor() as i32).clamp(0, img.w as i32 - 1);
    let y0 = (fy.floor() as i32).clamp(0, img.h as i32 - 1);
    let x1 = (x0 + 1).min(img.w as i32 - 1);
    let y1 = (y0 + 1).min(img.h as i32 - 1);
    let tx = (fx - fx.floor()).clamp(0.0, 1.0);
    let ty = (fy - fy.floor()).clamp(0.0, 1.0);
    let at = |x: i32, y: i32| {
        let o = (y as usize * img.w as usize + x as usize) * 4;
        [img.pixels[o], img.pixels[o + 1], img.pixels[o + 2], img.pixels[o + 3]]
    };
    let (p00, p10, p01, p11) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
    let mut out = [0u8; 4];
    for c in 0..4 {
        let top = p00[c] as f32 * (1.0 - tx) + p10[c] as f32 * tx;
        let bot = p01[c] as f32 * (1.0 - tx) + p11[c] as f32 * tx;
        out[c] = (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8;
    }
    out
}

pub fn color_to_pbgra(c: Color) -> [u8; 4] {
    let a = c.a.clamp(0.0, 1.0);
    let b = (c.b.clamp(0.0, 1.0) * a * 255.0).round() as u8;
    let g = (c.g.clamp(0.0, 1.0) * a * 255.0).round() as u8;
    let r = (c.r.clamp(0.0, 1.0) * a * 255.0).round() as u8;
    [b, g, r, (a * 255.0).round() as u8]
}

// ------------------------------------------------------------------ WIC decode & JPG encode

struct ComGuard(bool);
impl ComGuard {
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self(hr.is_ok())
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn wic_factory() -> Result<IWICImagingFactory, String> {
    unsafe {
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("WIC init failed: {e}"))
    }
}

/// Decodes a PNG, JPG, BMP, WebP, GIF or TIFF file into premultiplied BGRA (honouring EXIF orientation).
pub fn decode_file(path: &Path) -> Result<ImageBuf, String> {
    let _com = ComGuard::init();
    let factory = wic_factory()?;
    let wpath = wide(&path.to_string_lossy());
    let decoder = unsafe {
        factory
            .CreateDecoderFromFilename(PCWSTR(wpath.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnLoad)
            .map_err(|e| format!("Can't open image {}: {e}", path.display()))?
    };
    decode_from(&factory, &decoder)
}

/// Decodes encoded image bytes (PNG, JPG, BMP, WebP, GIF, TIFF) into premultiplied BGRA.
pub fn decode_bytes(bytes: &[u8]) -> Result<ImageBuf, String> {
    if bytes.is_empty() {
        return Err("Empty image data".into());
    }
    let _com = ComGuard::init();
    let factory = wic_factory()?;
    let stream = bytes_to_stream(bytes)?;
    let decoder = unsafe {
        factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)
            .map_err(|e| format!("Unsupported or corrupt image: {e}"))?
    };
    decode_from(&factory, &decoder)
}

fn decode_from(factory: &IWICImagingFactory, decoder: &IWICBitmapDecoder) -> Result<ImageBuf, String> {
    unsafe {
        let frame = decoder.GetFrame(0).map_err(|e| format!("Reading image frame failed: {e}"))?;
        let mut w = 0u32;
        let mut h = 0u32;
        frame.GetSize(&mut w, &mut h).map_err(|e| format!("Reading image size failed: {e}"))?;
        if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
            return Err(format!("Image size {w} × {h} is out of range (max {MAX_DIM})"));
        }

        let orient = exif_orientation(&frame);
        let source: IWICBitmapSource = if let Some(opts) = exif_to_wic_transform(orient) {
            let rot = factory.CreateBitmapFlipRotator().map_err(|e| format!("WIC rotator failed: {e}"))?;
            rot.Initialize(&frame, opts).map_err(|e| format!("WIC orient failed: {e}"))?;
            rot.cast().map_err(|e| format!("WIC cast failed: {e}"))?
        } else {
            frame.cast().map_err(|e| format!("WIC cast failed: {e}"))?
        };

        let mut rw = 0u32;
        let mut rh = 0u32;
        source.GetSize(&mut rw, &mut rh).map_err(|e| format!("Reading oriented size failed: {e}"))?;
        if rw == 0 || rh == 0 || rw > MAX_DIM || rh > MAX_DIM {
            return Err(format!("Image size {rw} × {rh} is out of range"));
        }

        let conv = factory.CreateFormatConverter().map_err(|e| format!("WIC converter failed: {e}"))?;
        conv.Initialize(
            &source,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeMedianCut,
        )
        .map_err(|e| format!("Converting image pixels failed: {e}"))?;

        let stride = rw.checked_mul(4).ok_or("Image stride overflow")?;
        let total = (stride as usize).checked_mul(rh as usize).ok_or("Image size overflow")?;
        let mut pixels = vec![0u8; total];
        conv.CopyPixels(std::ptr::null(), stride, &mut pixels)
            .map_err(|e| format!("Copying image pixels failed: {e}"))?;
        Ok(ImageBuf { w: rw, h: rh, pixels })
    }
}

/// Reads EXIF Orientation tag (1..8) if present; returns 1 on missing/unsupported metadata.
fn exif_orientation(frame: &IWICBitmapFrameDecode) -> u16 {
    unsafe {
        let Ok(reader) = frame.GetMetadataQueryReader() else { return 1 };
        for query in [w!("/app1/ifd/{ushort=274}"), w!("/ifd/{ushort=274}"), w!("System.Photo.Orientation")] {
            let mut val = PROPVARIANT::default();
            if reader.GetMetadataByName(query, &mut val).is_ok() {
                if let Ok(v) = u16::try_from(&val) {
                    if (1..=8).contains(&v) {
                        return v;
                    }
                }
            }
        }
        1
    }
}

fn exif_to_wic_transform(orient: u16) -> Option<WICBitmapTransformOptions> {
    match orient {
        2 => Some(WICBitmapTransformFlipHorizontal),
        3 => Some(WICBitmapTransformRotate180),
        4 => Some(WICBitmapTransformFlipVertical),
        5 => Some(WICBitmapTransformOptions(WICBitmapTransformRotate270.0 | WICBitmapTransformFlipHorizontal.0)),
        6 => Some(WICBitmapTransformRotate90),
        7 => Some(WICBitmapTransformOptions(WICBitmapTransformRotate90.0 | WICBitmapTransformFlipHorizontal.0)),
        8 => Some(WICBitmapTransformRotate270),
        _ => None,
    }
}

/// Encodes premultiplied BGRA into a high-quality JPEG (compositing transparency over `bg` RGB).
pub fn encode_jpg(pbgra: &[u8], w: u32, h: u32, bg: [u8; 3]) -> Result<Vec<u8>, String> {
    if w == 0 || h == 0 || pbgra.len() < w as usize * h as usize * 4 {
        return Err("Empty image".into());
    }
    let _com = ComGuard::init();
    let factory = wic_factory()?;
    let stream = unsafe {
        CreateStreamOnHGlobal(HGLOBAL::default(), true).map_err(|e| format!("CreateStreamOnHGlobal failed: {e}"))?
    };

    // Composite premultiplied BGRA onto opaque 24-bpp BGR (Windows WIC JPEG expects 24-bpp BGR).
    let stride = (w as usize * 3 + 3) & !3;
    let mut bgr = vec![0u8; stride * h as usize];
    let (bg_r, bg_g, bg_b) = (bg[0] as u16, bg[1] as u16, bg[2] as u16);
    for y in 0..h as usize {
        let srow = &pbgra[y * w as usize * 4..(y + 1) * w as usize * 4];
        let drow = &mut bgr[y * stride..y * stride + w as usize * 3];
        for (s, d) in srow.as_chunks::<4>().0.iter().zip(drow.as_chunks_mut::<3>().0) {
            let a = s[3];
            if a == 255 {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
            } else {
                let inv = 255 - a as u16;
                d[0] = (s[0] as u16 + (bg_b * inv + 127) / 255).min(255) as u8;
                d[1] = (s[1] as u16 + (bg_g * inv + 127) / 255).min(255) as u8;
                d[2] = (s[2] as u16 + (bg_r * inv + 127) / 255).min(255) as u8;
            }
        }
    }

    unsafe {
        let encoder = factory
            .CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())
            .map_err(|e| format!("JPEG encoder failed: {e}"))?;
        encoder
            .Initialize(&stream, WICBitmapEncoderNoCache)
            .map_err(|e| format!("JPEG encoder init failed: {e}"))?;
        let mut frame = None;
        let mut bag = None;
        encoder
            .CreateNewFrame(&mut frame, &mut bag)
            .map_err(|e| format!("JPEG frame failed: {e}"))?;
        let frame = frame.ok_or("JPEG frame missing")?;
        if let Some(bag) = &bag {
            let mut name = wide("ImageQuality");
            let prop = PROPBAG2 { pstrName: PWSTR(name.as_mut_ptr()), ..Default::default() };
            let val = VARIANT::from(JPG_QUALITY);
            let _ = bag.Write(1, &prop, &val);
        }
        frame.Initialize(bag.as_ref()).map_err(|e| format!("JPEG frame init failed: {e}"))?;
        frame.SetSize(w, h).map_err(|e| format!("JPEG SetSize failed: {e}"))?;
        let mut fmt = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut fmt).map_err(|e| format!("JPEG SetPixelFormat failed: {e}"))?;
        frame
            .WritePixels(h, stride as u32, &bgr)
            .map_err(|e| format!("JPEG WritePixels failed: {e}"))?;
        frame.Commit().map_err(|e| format!("JPEG frame commit failed: {e}"))?;
        encoder.Commit().map_err(|e| format!("JPEG encoder commit failed: {e}"))?;
    }

    stream_to_bytes(&stream)
}

fn bytes_to_stream(bytes: &[u8]) -> Result<IStream, String> {
    unsafe {
        let hg = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).map_err(|e| format!("GlobalAlloc failed: {e}"))?;
        let ptr = GlobalLock(hg) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(Some(hg));
            return Err("GlobalLock failed".into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        let _ = GlobalUnlock(hg);
        CreateStreamOnHGlobal(hg, true).map_err(|e| {
            let _ = GlobalFree(Some(hg));
            format!("CreateStreamOnHGlobal failed: {e}")
        })
    }
}

fn stream_to_bytes(stream: &IStream) -> Result<Vec<u8>, String> {
    unsafe {
        let mut stat = std::mem::zeroed();
        stream.Stat(&mut stat, windows::Win32::System::Com::STATFLAG_NONAME).map_err(|e| format!("Stream Stat failed: {e}"))?;
        let len = stat.cbSize as usize;
        let hg = GetHGlobalFromStream(stream).map_err(|e| format!("GetHGlobalFromStream failed: {e}"))?;
        let cap = GlobalSize(hg);
        let n = len.min(cap);
        let ptr = GlobalLock(hg) as *const u8;
        if ptr.is_null() {
            return Err("GlobalLock failed".into());
        }
        let out = std::slice::from_raw_parts(ptr, n).to_vec();
        let _ = GlobalUnlock(hg);
        Ok(out)
    }
}

/// Whether `path` has a file extension we offer to open as an image.
pub fn is_image_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else { return false };
    matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "bmp" | "webp" | "gif" | "tif" | "tiff")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px_at(img: &ImageBuf, x: u32, y: u32) -> [u8; 4] {
        let o = (y as usize * img.w as usize + x as usize) * 4;
        [img.pixels[o], img.pixels[o + 1], img.pixels[o + 2], img.pixels[o + 3]]
    }

    fn grid(w: u32, h: u32) -> ImageBuf {
        let mut pixels = vec![0u8; w as usize * h as usize * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y as usize * w as usize + x as usize) * 4;
                pixels[o] = x as u8;
                pixels[o + 1] = y as u8;
                pixels[o + 2] = (x + y * 10) as u8;
                pixels[o + 3] = 255;
            }
        }
        ImageBuf { w, h, pixels }
    }

    #[test]
    fn rotate_and_flip_round_trip() {
        let g = grid(5, 3);
        assert_eq!(g.flip_h().flip_h(), g);
        assert_eq!(g.flip_v().flip_v(), g);
        assert_eq!(g.rotate_cw().rotate_ccw(), g);
        assert_eq!(g.rotate_cw().rotate_cw().rotate_cw().rotate_cw(), g);
        let cw = g.rotate_cw();
        assert_eq!((cw.w, cw.h), (3, 5));
        assert_eq!(px_at(&cw, 2, 0), px_at(&g, 0, 0));
        assert_eq!(px_at(&cw, 0, 4), px_at(&g, 4, 2));
    }

    #[test]
    fn split_mirror_replace_and_extend() {
        let g = grid(6, 2);
        // Vertical Replace L->R at center (3): columns 0,1,2 -> 0,1,2,2,1,0
        let m = g.split_mirror(MirrorAxis::Vertical, 3, MirrorDir::Forward, MirrorMode::Replace);
        assert_eq!((m.w, m.h), (6, 2));
        for (dst_x, src_x) in [(0, 0), (1, 1), (2, 2), (3, 2), (4, 1), (5, 0)] {
            assert_eq!(px_at(&m, dst_x, 0), px_at(&g, src_x, 0));
        }
        // Vertical Replace L->R at x=2: cols 0,1 -> mirrored to 2,3; cols 4,5 stay original
        let m2 = g.split_mirror(MirrorAxis::Vertical, 2, MirrorDir::Forward, MirrorMode::Replace);
        for (dst_x, src_x) in [(0, 0), (1, 1), (2, 1), (3, 0), (4, 4), (5, 5)] {
            assert_eq!(px_at(&m2, dst_x, 0), px_at(&g, src_x, 0));
        }
        // Vertical Extend L->R at x=2: output width 4 -> 0,1,1,0
        let ext = g.split_mirror(MirrorAxis::Vertical, 2, MirrorDir::Forward, MirrorMode::Extend);
        assert_eq!((ext.w, ext.h), (4, 2));
        for (dst_x, src_x) in [(0, 0), (1, 1), (2, 1), (3, 0)] {
            assert_eq!(px_at(&ext, dst_x, 0), px_at(&g, src_x, 0));
        }
        // Horizontal Extend Reverse at y=1 on 6x4 -> source rows 1..4 (3 rows), output height 6: 3,2,1,1,2,3
        let g4 = grid(3, 4);
        let hext = g4.split_mirror(MirrorAxis::Horizontal, 1, MirrorDir::Reverse, MirrorMode::Extend);
        assert_eq!((hext.w, hext.h), (3, 6));
        for (dst_y, src_y) in [(0, 3), (1, 2), (2, 1), (3, 1), (4, 2), (5, 3)] {
            assert_eq!(px_at(&hext, 0, dst_y), px_at(&g4, 0, src_y));
        }
    }

    #[test]
    fn crop_and_outward_expand_transparent() {
        let g = grid(4, 4);
        let exp = g.crop_or_expand(-2, -1, 6, 5, Color::hexa(0, 0.0));
        assert_eq!((exp.w, exp.h), (8, 6));
        assert_eq!(px_at(&exp, 0, 0), [0, 0, 0, 0]);
        assert_eq!(px_at(&exp, 2, 1), px_at(&g, 0, 0));
        assert_eq!(px_at(&exp, 5, 4), px_at(&g, 3, 3));
        assert_eq!(px_at(&exp, 7, 5), [0, 0, 0, 0]);
    }

    #[test]
    fn region_clear_and_stamp_alpha_over() {
        let base = ImageBuf::new_filled(4, 4, Color::hex(0x0000FF)); // opaque blue (B=255,G=0,R=0,A=255)
        let cleared = base.clear_region(1, 1, 2, 2, Color::hexa(0, 0.0));
        assert_eq!(px_at(&cleared, 1, 1), [0, 0, 0, 0]);
        assert_eq!(px_at(&cleared, 0, 0), [255, 0, 0, 255]);
        // Semi-transparent red over opaque blue: premul R=128, A=128 over B=255, A=255
        let patch = ImageBuf::new_filled(2, 2, Color::hexa(0xFF0000, 0.5));
        let stamped = base.stamp_over(&patch, 0, 0, 2, 2);
        let p = px_at(&stamped, 0, 0);
        assert_eq!(p[3], 255);
        assert!((p[0] as i32 - 127).abs() <= 2);
        assert!((p[2] as i32 - 128).abs() <= 2);
    }

    #[test]
    fn wic_jpg_encode_and_decode_round_trip() {
        let mut img = ImageBuf::new_filled(32, 24, Color::hexa(0, 0.0));
        // Put an opaque red square in the center; transparent border should composite to white.
        let red = ImageBuf::new_filled(16, 12, Color::hex(0xFF0000));
        img = img.stamp_over(&red, 8, 6, 16, 12);
        let jpg = encode_jpg(&img.pixels, img.w, img.h, [255, 255, 255]).expect("encode_jpg");
        assert!(jpg.starts_with(&[0xFF, 0xD8]));
        let dec = decode_bytes(&jpg).expect("decode_bytes");
        assert_eq!((dec.w, dec.h), (32, 24));
        // Corner should be near white (255, 255, 255)
        let (r, g, b, a) = dec.pixel_straight(0, 0);
        assert_eq!(a, 255);
        assert!(r > 240 && g > 240 && b > 240, "expected white corner, got {r},{g},{b}");
        // Center should be strongly red
        let (r, g, b, _) = dec.pixel_straight(16, 12);
        assert!(r > 200 && g < 40 && b < 40, "expected red center, got {r},{g},{b}");
    }
}
