//! Clipboard publishing. The saved file goes on the clipboard as CF_HDROP (paste into
//! Explorer, chat apps, mail...), optionally together with the pixels as "PNG" and CF_DIB.
//!
//! All data is rendered up front into HGLOBALs (no delayed rendering), so the clipboard
//! content stays valid regardless of what happens to this process afterwards.

use std::path::{Path, PathBuf};

use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, POINT};
use windows::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BITMAPV5HEADER, BI_BITFIELDS, BI_RGB};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DragQueryFileW, DROPFILES, HDROP};

/// Ready-to-publish clipboard payload. Built on the worker thread.
pub struct Payload {
    items: Vec<(u32, HGLOBAL)>,
}

// HGLOBALs are plain process-wide memory handles.
unsafe impl Send for Payload {}

impl Drop for Payload {
    fn drop(&mut self) {
        for (_, h) in self.items.drain(..) {
            unsafe {
                let _ = GlobalFree(Some(h));
            }
        }
    }
}

fn alloc(bytes: &[u8]) -> Option<HGLOBAL> {
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)).ok()?;
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(h));
            return None;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(h);
        Some(h)
    }
}

/// Ready-to-publish clipboard image data: premultiplied BGRA pixels + size + optional encoded PNG.
pub struct ClipImage<'a> {
    pub bgra: &'a [u8],
    pub w: u32,
    pub h: u32,
    pub png: Option<&'a [u8]>,
}

impl Payload {
    pub fn build(path: Option<&Path>, image: Option<ClipImage<'_>>) -> Payload {
        let mut items = Vec::new();
        unsafe {
            if let Some(path) = path {
                let wpath: Vec<u16> = path.as_os_str().encode_wide_vec();
                // CF_HDROP: DROPFILES header + double-NUL terminated wide path list.
                let header = DROPFILES {
                    pFiles: std::mem::size_of::<DROPFILES>() as u32,
                    pt: POINT::default(),
                    fNC: false.into(),
                    fWide: true.into(),
                };
                let mut buf = Vec::with_capacity(std::mem::size_of::<DROPFILES>() + (wpath.len() + 2) * 2);
                buf.extend_from_slice(std::slice::from_raw_parts(
                    &header as *const _ as *const u8,
                    std::mem::size_of::<DROPFILES>(),
                ));
                for c in wpath.iter().chain([0u16, 0u16].iter()) {
                    buf.extend_from_slice(&c.to_le_bytes());
                }
                if let Some(h) = alloc(&buf) {
                    items.push((CF_HDROP.0 as u32, h));
                }
                // Tell Explorer a paste should copy (not move) the file.
                let effect = RegisterClipboardFormatW(w!("Preferred DropEffect"));
                if effect != 0 {
                    if let Some(h) = alloc(&1u32.to_le_bytes()) {
                        items.push((effect, h));
                    }
                }
                let fname = RegisterClipboardFormatW(w!("FileNameW"));
                if fname != 0 {
                    let mut b = Vec::new();
                    for c in wpath.iter().chain([0u16].iter()) {
                        b.extend_from_slice(&c.to_le_bytes());
                    }
                    if let Some(h) = alloc(&b) {
                        items.push((fname, h));
                    }
                }
            }
            if let Some(ClipImage { bgra, w, h, png }) = image {
                if let Some(png) = png {
                    let png_fmt = RegisterClipboardFormatW(w!("PNG"));
                    if png_fmt != 0 {
                        if let Some(hg) = alloc(png) {
                            items.push((png_fmt, hg));
                        }
                    }
                }
                if let Some(hg) = dib(bgra, w, h) {
                    items.push((CF_DIB.0 as u32, hg));
                }
            }
        }
        Payload { items }
    }

    /// Decodes the CF_HDROP item back into paths, and lists the formats (developer harness).
    #[cfg(feature = "devtools")]
    pub fn dev_describe(&self) -> (Vec<String>, Vec<u32>) {
        use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
        let mut files = Vec::new();
        for (fmt, h) in &self.items {
            if *fmt == CF_HDROP.0 as u32 {
                unsafe {
                    let hd = HDROP(h.0);
                    let n = DragQueryFileW(hd, u32::MAX, None);
                    for i in 0..n {
                        let mut buf = [0u16; 1024];
                        let len = DragQueryFileW(hd, i, Some(&mut buf)) as usize;
                        files.push(String::from_utf16_lossy(&buf[..len]));
                    }
                }
            }
        }
        (files, self.items.iter().map(|(f, _)| *f).collect())
    }

    /// Tries once to publish. On success the clipboard owns the memory.
    /// Returns false if the clipboard is currently held by another process.
    pub fn publish(&mut self, owner: HWND) -> bool {
        unsafe {
            if OpenClipboard(Some(owner)).is_err() {
                return false;
            }
            let _ = EmptyClipboard();
            let mut published = Vec::new();
            for (i, (fmt, h)) in self.items.iter().enumerate() {
                if SetClipboardData(*fmt, Some(HANDLE(h.0))).is_ok() {
                    published.push(i);
                }
            }
            let _ = CloseClipboard();
            // Ownership of successfully set handles moved to the system.
            for i in published.into_iter().rev() {
                self.items.remove(i);
            }
            true
        }
    }
}

/// 32-bpp bottom-up CF_DIB; Windows synthesizes CF_BITMAP / CF_DIBV5 from it.
fn dib(bgra: &[u8], w: u32, h: u32) -> Option<HGLOBAL> {
    let header = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w as i32,
        biHeight: h as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: w * h * 4,
        ..Default::default()
    };
    let hsize = std::mem::size_of::<BITMAPINFOHEADER>();
    let total = hsize + (w * h * 4) as usize;
    unsafe {
        let hg = GlobalAlloc(GMEM_MOVEABLE, total).ok()?;
        let p = GlobalLock(hg) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(hg));
            return None;
        }
        std::ptr::copy_nonoverlapping(&header as *const _ as *const u8, p, hsize);
        let row = (w * 4) as usize;
        let dst = std::slice::from_raw_parts_mut(p.add(hsize), total - hsize);
        for y in 0..h as usize {
            let src = &bgra[y * row..(y + 1) * row];
            let d = &mut dst[(h as usize - 1 - y) * row..(h as usize - y) * row];
            d.copy_from_slice(src);
            // Composite premultiplied transparency over white for opaque CF_DIB receivers.
            for px in d.as_chunks_mut::<4>().0 {
                let inv = 255 - px[3];
                if inv != 0 {
                    px[0] = px[0].saturating_add(inv);
                    px[1] = px[1].saturating_add(inv);
                    px[2] = px[2].saturating_add(inv);
                }
                px[3] = 255;
            }
        }
        let _ = GlobalUnlock(hg);
        Some(hg)
    }
}

/// Reads plain text from the clipboard.
pub fn get_text(owner: HWND) -> Option<String> {
    unsafe {
        OpenClipboard(Some(owner)).ok()?;
        let text = (|| {
            let h = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
            let hg = HGLOBAL(h.0);
            let p = GlobalLock(hg) as *const u16;
            if p.is_null() {
                return None;
            }
            let max = GlobalSize(hg) / 2;
            let mut len = 0;
            while len < max && *p.add(len) != 0 {
                len += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
            let _ = GlobalUnlock(hg);
            Some(s)
        })();
        let _ = CloseClipboard();
        text
    }
}

/// Plain text (text box copy/cut).
pub fn set_text(owner: HWND, text: &str) -> bool {
    text_payload(text).is_some_and(|mut p| p.publish(owner))
}

/// Plain text as a payload, to publish (and retry while the clipboard is busy) later.
pub fn text_payload(text: &str) -> Option<Payload> {
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let bytes: Vec<u8> = wide.iter().flat_map(|c| c.to_le_bytes()).collect();
    let h = alloc(&bytes)?;
    Some(Payload { items: vec![(CF_UNICODETEXT.0 as u32, h)] })
}

/// Copies a sub-region image patch (in-editor Cut / Copy) as `"PNG"` + `CF_DIB`.
pub fn set_image_only(owner: HWND, pbgra: &[u8], w: u32, h: u32) -> bool {
    if w == 0 || h == 0 {
        return false;
    }
    let png = crate::pngfast::encode_rgba_auto(pbgra, w, h, &|_| {});
    let mut p = Payload::build(None, Some(ClipImage { bgra: pbgra, w, h, png: Some(&png) }));
    p.publish(owner)
}

/// Reads an image from the clipboard: `"PNG"` (alpha-preserving) → `CF_DIBV5` → `CF_DIB` →
/// single-file `CF_HDROP` image. Returns `Ok(None)` when the clipboard holds no image.
pub fn get_image(owner: HWND) -> Result<Option<crate::imageio::ImageBuf>, String> {
    let (png_bytes, dibv5_bytes, dib_bytes, file_path) = unsafe {
        if OpenClipboard(Some(owner)).is_err() {
            return Err("Could not open the clipboard.".into());
        }
        let read_raw = |fmt: u32| -> Option<Vec<u8>> {
            let h = GetClipboardData(fmt).ok()?;
            let hg = HGLOBAL(h.0);
            let len = GlobalSize(hg);
            if len == 0 {
                return None;
            }
            let ptr = GlobalLock(hg) as *const u8;
            if ptr.is_null() {
                return None;
            }
            let v = std::slice::from_raw_parts(ptr, len).to_vec();
            let _ = GlobalUnlock(hg);
            Some(v)
        };
        let png_fmt = RegisterClipboardFormatW(w!("PNG"));
        let png = if png_fmt != 0 { read_raw(png_fmt) } else { None };
        let dibv5 = if png.is_none() { read_raw(CF_DIBV5.0 as u32) } else { None };
        let dib = if png.is_none() && dibv5.is_none() { read_raw(CF_DIB.0 as u32) } else { None };
        let file = if png.is_none() && dibv5.is_none() && dib.is_none() {
            GetClipboardData(CF_HDROP.0 as u32).ok().and_then(|h| {
                let hd = HDROP(h.0);
                if DragQueryFileW(hd, u32::MAX, None) != 1 {
                    return None;
                }
                let mut buf = [0u16; 1024];
                let n = DragQueryFileW(hd, 0, Some(&mut buf)) as usize;
                let p = PathBuf::from(String::from_utf16_lossy(&buf[..n]));
                crate::imageio::is_image_path(&p).then_some(p)
            })
        } else {
            None
        };
        let _ = CloseClipboard();
        (png, dibv5, dib, file)
    };

    if let Some(bytes) = png_bytes {
        return crate::imageio::decode_bytes(&bytes).map(Some);
    }
    if let Some(bytes) = dibv5_bytes {
        return parse_dib(&bytes, true).map(Some);
    }
    if let Some(bytes) = dib_bytes {
        return parse_dib(&bytes, false).map(Some);
    }
    if let Some(path) = file_path {
        return crate::imageio::decode_file(&path).map(Some);
    }
    Ok(None)
}

fn parse_dib(bytes: &[u8], is_v5: bool) -> Result<crate::imageio::ImageBuf, String> {
    let hdr_min = std::mem::size_of::<BITMAPINFOHEADER>();
    if bytes.len() < hdr_min {
        return Err("Clipboard DIB header is truncated.".into());
    }
    let hdr: BITMAPINFOHEADER = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const BITMAPINFOHEADER) };
    let header_size = hdr.biSize as usize;
    if header_size < hdr_min || header_size > bytes.len() {
        return Err("Invalid clipboard DIB header size.".into());
    }
    let w = hdr.biWidth;
    let raw_h = hdr.biHeight;
    if w <= 0 || raw_h == 0 {
        return Err("Clipboard image has zero dimensions.".into());
    }
    let top_down = raw_h < 0;
    let h = raw_h.unsigned_abs();
    let w = w as u32;
    if w > crate::imageio::MAX_DIM || h > crate::imageio::MAX_DIM {
        return Err(format!("Clipboard image {w} × {h} is too large."));
    }

    let comp = hdr.biCompression;
    let mut pixel_off = header_size;
    // For BITMAPINFOHEADER (40 bytes) with BI_BITFIELDS, 3 DWORD channel masks follow the header.
    let mut masks = [0x00FF0000u32, 0x0000FF00u32, 0x000000FFu32, 0xFF000000u32];
    let mut has_v5_alpha_mask = false;
    if is_v5 && header_size >= std::mem::size_of::<BITMAPV5HEADER>() {
        let v5: BITMAPV5HEADER = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const BITMAPV5HEADER) };
        if comp == BI_BITFIELDS.0 {
            masks = [v5.bV5RedMask, v5.bV5GreenMask, v5.bV5BlueMask, v5.bV5AlphaMask];
        }
        has_v5_alpha_mask = v5.bV5AlphaMask != 0;
    } else if comp == BI_BITFIELDS.0 && header_size == hdr_min {
        if bytes.len() < pixel_off + 12 {
            return Err("Clipboard DIB bitfields truncated.".into());
        }
        masks[0] = u32::from_le_bytes(bytes[pixel_off..pixel_off + 4].try_into().unwrap());
        masks[1] = u32::from_le_bytes(bytes[pixel_off + 4..pixel_off + 8].try_into().unwrap());
        masks[2] = u32::from_le_bytes(bytes[pixel_off + 8..pixel_off + 12].try_into().unwrap());
        masks[3] = 0;
        pixel_off += 12;
    }

    if comp != BI_RGB.0 && comp != BI_BITFIELDS.0 {
        return Err("Unsupported compressed clipboard DIB format.".into());
    }

    let bpp = hdr.biBitCount;
    if bpp != 24 && bpp != 32 {
        return Err(format!("Unsupported clipboard DIB bit depth ({bpp}-bit)."));
    }

    let row_bytes = (w as usize * bpp as usize).div_ceil(32) * 4;
    let need = pixel_off.checked_add(row_bytes.checked_mul(h as usize).ok_or("DIB overflow")?).ok_or("DIB overflow")?;
    if bytes.len() < need {
        return Err("Clipboard DIB pixel data is truncated.".into());
    }

    let mut out = vec![0u8; w as usize * h as usize * 4];
    if bpp == 24 {
        for y in 0..h as usize {
            let sy = if top_down { y } else { h as usize - 1 - y };
            let src = &bytes[pixel_off + sy * row_bytes..];
            let dst = &mut out[y * w as usize * 4..(y + 1) * w as usize * 4];
            for x in 0..w as usize {
                dst[x * 4] = src[x * 3];
                dst[x * 4 + 1] = src[x * 3 + 1];
                dst[x * 4 + 2] = src[x * 3 + 2];
                dst[x * 4 + 3] = 255;
            }
        }
        return Ok(crate::imageio::ImageBuf { w, h, pixels: out });
    }

    // 32-bpp: extract channels using masks (BI_RGB is standard BGRA).
    let (r_sh, g_sh, b_sh, a_sh) = (
        masks[0].trailing_zeros(),
        masks[1].trailing_zeros(),
        masks[2].trailing_zeros(),
        masks[3].trailing_zeros(),
    );
    let mut any_alpha = false;
    let mut all_alpha_zero = true;
    for y in 0..h as usize {
        let sy = if top_down { y } else { h as usize - 1 - y };
        let src = &bytes[pixel_off + sy * row_bytes..];
        let dst = &mut out[y * w as usize * 4..(y + 1) * w as usize * 4];
        for x in 0..w as usize {
            let v = u32::from_le_bytes(src[x * 4..x * 4 + 4].try_into().unwrap());
            let (b, g, r, a) = if comp == BI_BITFIELDS.0 {
                (
                    ((v & masks[2]) >> b_sh) as u8,
                    ((v & masks[1]) >> g_sh) as u8,
                    ((v & masks[0]) >> r_sh) as u8,
                    if masks[3] != 0 { ((v & masks[3]) >> a_sh) as u8 } else { 255 },
                )
            } else {
                (src[x * 4], src[x * 4 + 1], src[x * 4 + 2], src[x * 4 + 3])
            };
            if a != 0 {
                all_alpha_zero = false;
            }
            if a != 255 {
                any_alpha = true;
            }
            dst[x * 4] = b;
            dst[x * 4 + 1] = g;
            dst[x * 4 + 2] = r;
            dst[x * 4 + 3] = a;
        }
    }

    // Legacy GDI / apps often leave the 4th byte as 0 for opaque 32-bpp DIBs.
    let use_alpha = (has_v5_alpha_mask || any_alpha) && !all_alpha_zero;
    if !use_alpha {
        for px in out.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    } else {
        // Premultiply straight BGRA -> PBGRA.
        for px in out.as_chunks_mut::<4>().0 {
            let a = px[3] as u16;
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            } else if a < 255 {
                px[0] = ((px[0] as u16 * a + 127) / 255) as u8;
                px[1] = ((px[1] as u16 * a + 127) / 255) as u8;
                px[2] = ((px[2] as u16 * a + 127) / 255) as u8;
            }
        }
    }
    Ok(crate::imageio::ImageBuf { w, h, pixels: out })
}

trait EncodeWideVec {
    fn encode_wide_vec(&self) -> Vec<u16>;
}

impl EncodeWideVec for std::ffi::OsStr {
    fn encode_wide_vec(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_dib_24bpp_bottom_up() {
        let (w, h) = (3i32, 2i32);
        let row = (w as usize * 24).div_ceil(32) * 4; // 12 bytes per row
        let hdr = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: h,
            biPlanes: 1,
            biBitCount: 24,
            biCompression: BI_RGB.0,
            biSizeImage: (row * h as usize) as u32,
            ..Default::default()
        };
        let mut bytes = vec![0u8; std::mem::size_of::<BITMAPINFOHEADER>() + row * h as usize];
        unsafe {
            std::ptr::copy_nonoverlapping(&hdr as *const _ as *const u8, bytes.as_mut_ptr(), std::mem::size_of::<BITMAPINFOHEADER>());
        }
        let off = std::mem::size_of::<BITMAPINFOHEADER>();
        // Bottom row (y=1): blue pixel at x=0
        bytes[off] = 250;
        bytes[off + 1] = 10;
        bytes[off + 2] = 20;
        // Top row (y=0): red pixel at x=2
        bytes[off + row + 6] = 5;
        bytes[off + row + 7] = 15;
        bytes[off + row + 8] = 240;

        let img = parse_dib(&bytes, false).expect("parse 24-bpp DIB");
        assert_eq!((img.w, img.h), (3, 2));
        assert_eq!(img.pixel_straight(0, 1), (20, 10, 250, 255));
        assert_eq!(img.pixel_straight(2, 0), (240, 15, 5, 255));
    }

    #[test]
    fn parse_dib_v5_premultiplies_alpha() {
        let hdr = BITMAPV5HEADER {
            bV5Size: std::mem::size_of::<BITMAPV5HEADER>() as u32,
            bV5Width: 2,
            bV5Height: -1, // top-down
            bV5Planes: 1,
            bV5BitCount: 32,
            bV5Compression: BI_BITFIELDS,
            bV5RedMask: 0x00FF0000,
            bV5GreenMask: 0x0000FF00,
            bV5BlueMask: 0x000000FF,
            bV5AlphaMask: 0xFF000000,
            ..Default::default()
        };
        let hsize = std::mem::size_of::<BITMAPV5HEADER>();
        let mut bytes = vec![0u8; hsize + 8];
        unsafe {
            std::ptr::copy_nonoverlapping(&hdr as *const _ as *const u8, bytes.as_mut_ptr(), hsize);
        }
        // Pixel 0: straight red 200, alpha 128 -> premul R ~100, A=128
        bytes[hsize..hsize + 4].copy_from_slice(&0x80C80000u32.to_le_bytes());
        // Pixel 1: fully transparent
        bytes[hsize + 4..hsize + 8].copy_from_slice(&0x00FFFFFFu32.to_le_bytes());

        let img = parse_dib(&bytes, true).expect("parse DIBV5");
        assert_eq!(img.pixels[3], 128);
        assert!((img.pixels[2] as i32 - 100).abs() <= 1);
        assert_eq!(&img.pixels[4..8], &[0, 0, 0, 0]);
    }
}
