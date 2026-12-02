//! Clipboard publishing. The saved file goes on the clipboard as CF_HDROP (paste into
//! Explorer, chat apps, mail...), optionally together with the pixels as "PNG" and CF_DIB.
//!
//! All data is rendered up front into HGLOBALs (no delayed rendering), so the clipboard
//! content stays valid regardless of what happens to this process afterwards.

use std::path::Path;

use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, POINT};
use windows::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_RGB};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::DROPFILES;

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

impl Payload {
    /// `bgra`: top-down BGRA rows (alpha ignored), `png`: the encoded file bytes.
    pub fn build(path: Option<&Path>, image: Option<(&[u8], u32, u32, &[u8])>) -> Payload {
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
            if let Some((bgra, w, h, png)) = image {
                let png_fmt = RegisterClipboardFormatW(w!("PNG"));
                if png_fmt != 0 {
                    if let Some(hg) = alloc(png) {
                        items.push((png_fmt, hg));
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
            for px in d.as_chunks_mut::<4>().0 {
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
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let bytes: Vec<u8> = wide.iter().flat_map(|c| c.to_le_bytes()).collect();
    let Some(h) = alloc(&bytes) else { return false };
    let mut p = Payload { items: vec![(CF_UNICODETEXT.0 as u32, h)] };
    p.publish(owner)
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
