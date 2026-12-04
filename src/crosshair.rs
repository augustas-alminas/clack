//! Overlay crosshair cursors.
//!
//! The system cross (`IDC_CROSS`) inverts the pixels under it: black on a white page, white
//! on a dark one. Over mid-grey it disappears, and the overlay's dim turns a white page into
//! exactly that. So the clear (selected) area keeps the system cross, and the dimmed area,
//! which the dim keeps darker than mid-grey, gets a light copy of it: the same shape, size
//! and hotspot from the user's pointer scheme, with the inverting pixels made white and a
//! soft dark edge so the arms still read where they reach into the clear area. Custom
//! cursors are not rescaled by Windows, so the copy is built per pixel size (monitor scale ×
//! the accessibility pointer size) on first use and kept.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_NOEXPAND, RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ};
use windows::Win32::UI::WindowsAndMessaging::*;

const WHITE: u32 = 0xFFFF_FFFF;
/// Black at 50%: darkens whatever is beside the white core without a hard outline.
const EDGE: u32 = 0x8000_0000;

/// Light copies of the system cross by pixel size.
pub struct Crosshair {
    /// Pointer size from Settings > Accessibility > Mouse pointer (32 = default).
    base: u32,
    /// The scheme's crosshair file, to notice a changed pointer scheme or colour.
    scheme: Vec<u16>,
    /// By size; `None` where building failed, so it is not retried on every move.
    light: RefCell<Vec<(u32, Option<HCURSOR>)>>,
    /// Copies of an earlier scheme; one may still be the cursor on screen, so they are only
    /// destroyed with the rest.
    retired: Vec<HCURSOR>,
}

impl Crosshair {
    pub fn new() -> Self {
        Crosshair { base: pointer_base_size(), scheme: scheme_crosshair(), light: RefCell::new(Vec::new()), retired: Vec::new() }
    }

    /// Picks up a changed pointer size or scheme (cheap: two registry reads).
    pub fn refresh(&mut self) {
        self.base = pointer_base_size();
        let scheme = scheme_crosshair();
        if scheme != self.scheme {
            self.scheme = scheme;
            self.retired.extend(self.light.get_mut().drain(..).filter_map(|(_, c)| c));
        }
    }

    /// The system cross, for undimmed areas (Windows sizes it for each monitor itself).
    pub fn system() -> Option<HCURSOR> {
        unsafe { LoadCursorW(None, IDC_CROSS) }.ok()
    }

    /// The light cross for a dimmed area on a monitor at `scale` (1.0 = 96 DPI).
    pub fn light(&self, scale: f32) -> Option<HCURSOR> {
        let size = cursor_size(self.base, scale);
        let mut cache = self.light.borrow_mut();
        if let Some(&(_, c)) = cache.iter().find(|(s, _)| *s == size) {
            return c;
        }
        let c = build_light(size);
        cache.push((size, c));
        c
    }
}

impl Drop for Crosshair {
    fn drop(&mut self) {
        for c in self.light.get_mut().drain(..).filter_map(|(_, c)| c).chain(self.retired.drain(..)) {
            unsafe {
                let _ = DestroyCursor(c);
            }
        }
    }
}

fn pointer_base_size() -> u32 {
    let mut v = 32u32;
    let mut n = 4u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Control Panel\\Cursors"),
            w!("CursorBaseSize"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut n),
        )
        .is_ok()
    };
    if ok {
        v.clamp(32, 256)
    } else {
        32
    }
}

/// `HKCU\Control Panel\Cursors\Crosshair` as stored (empty when unset).
fn scheme_crosshair() -> Vec<u16> {
    let mut buf = [0u16; 520];
    let mut n = std::mem::size_of_val(&buf) as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Control Panel\\Cursors"),
            w!("Crosshair"),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut n),
        )
        .is_ok()
    };
    if ok {
        buf[..(n as usize / 2).min(buf.len())].to_vec()
    } else {
        Vec::new()
    }
}

/// Bitmap edge in pixels: what the system cross gets on that monitor.
fn cursor_size(base: u32, scale: f32) -> u32 {
    ((base as f32 * scale).round() as u32).clamp(16, 256)
}

fn build_light(size: u32) -> Option<HCURSOR> {
    unsafe {
        let shared = LoadCursorW(None, IDC_CROSS).ok()?;
        // Reloaded from its file at `size`, the cross stays crisp; failing that, the shared
        // one is drawn scaled.
        let sized = CopyImage(HANDLE(shared.0), IMAGE_CURSOR, size as i32, size as i32, LR_COPYFROMRESOURCE)
            .ok()
            .map(|h| HCURSOR(h.0));
        let src = HICON(sized.unwrap_or(shared).0);
        let hot = hotspot(src, size);
        let on_black = render(src, size, 0x00_0000);
        let on_white = render(src, size, 0xFF_FFFF);
        if let Some(c) = sized {
            let _ = DestroyCursor(c);
        }
        let (Some(hot), Some(on_black), Some(on_white)) = (hot, on_black, on_white) else {
            return None;
        };
        make_cursor(&lighten(&on_black, &on_white, size as usize), size, hot)
    }
}

/// Hotspot of `icon` once drawn at `size`.
unsafe fn hotspot(icon: HICON, size: u32) -> Option<(u32, u32)> {
    let mut info = ICONINFO::default();
    GetIconInfo(icon, &mut info).ok()?;
    let mut bm = BITMAP::default();
    let got = GetObjectW(info.hbmMask.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _));
    let _ = DeleteObject(info.hbmMask.into());
    if !info.hbmColor.is_invalid() {
        let _ = DeleteObject(info.hbmColor.into());
    }
    if got == 0 || bm.bmWidth <= 0 {
        return None;
    }
    let k = size as f32 / bm.bmWidth as f32;
    let at = |v: u32| ((v as f32 * k) as u32).min(size - 1);
    Some((at(info.xHotspot), at(info.yHotspot)))
}

/// `icon` drawn at `size` over a solid background: top-down 0RGB pixels.
unsafe fn render(icon: HICON, size: u32, bg: u32) -> Option<Vec<u32>> {
    let n = size as usize;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32), // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let dib = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
    let dc = CreateCompatibleDC(None);
    let mut out = None;
    if !bits.is_null() && !dc.is_invalid() {
        let px = std::slice::from_raw_parts_mut(bits as *mut u32, n * n);
        px.fill(bg);
        let old = SelectObject(dc, dib.into());
        if DrawIconEx(dc, 0, 0, icon, size as i32, size as i32, 0, None, DI_NORMAL).is_ok() {
            out = Some(px.iter().map(|p| p & 0xFF_FFFF).collect());
        }
        SelectObject(dc, old);
    }
    let _ = DeleteDC(dc);
    let _ = DeleteObject(dib.into());
    out
}

/// Straight-alpha ARGB pixels of the light cross, from the cursor drawn over black and over
/// white. Inverting pixels (white over black, black over white) become white, transparent
/// ones next to them get the soft edge, and anything the scheme drew in colour is kept.
fn lighten(on_black: &[u32], on_white: &[u32], n: usize) -> Vec<u32> {
    let ch = |p: u32, s: u32| ((p >> s) & 0xFF) as i32;
    let sum = |p: u32| ch(p, 16) + ch(p, 8) + ch(p, 0);
    let inverts = |i: usize| sum(on_white[i]) < sum(on_black[i]);
    let mut out = vec![0u32; n * n];
    for (i, o) in out.iter_mut().enumerate() {
        let (b, w) = (on_black[i], on_white[i]);
        *o = if inverts(i) {
            WHITE
        } else {
            // Over black the colour is premultiplied by alpha; over white it gains 1 - alpha.
            let a = (255 - (ch(w, 8) - ch(b, 8))).clamp(0, 255);
            if a == 0 {
                0
            } else {
                let un = |s: u32| ((ch(b, s) * 255 / a).min(255) as u32) << s;
                ((a as u32) << 24) | un(16) | un(8) | un(0)
            }
        };
    }
    for y in 0..n {
        for x in 0..n {
            if out[y * n + x] != 0 {
                continue;
            }
            let near = (y.saturating_sub(1)..(y + 2).min(n))
                .any(|ny| (x.saturating_sub(1)..(x + 2).min(n)).any(|nx| inverts(ny * n + nx)));
            if near {
                out[y * n + x] = EDGE;
            }
        }
    }
    out
}

/// A cursor from top-down straight-alpha ARGB pixels.
fn make_cursor(px: &[u32], size: u32, (hx, hy): (u32, u32)) -> Option<HCURSOR> {
    let n = size as usize;
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: size as i32, // bottom-up
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let color = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            let _ = DeleteObject(color.into());
            return None;
        }
        let dst = std::slice::from_raw_parts_mut(bits as *mut u32, n * n);
        for (y, row) in px.chunks_exact(n).enumerate() {
            dst[(n - 1 - y) * n..(n - y) * n].copy_from_slice(row);
        }
        // The alpha channel decides; the AND mask just has to exist (rows are WORD-aligned).
        let mask_bits = vec![0u8; size.div_ceil(16) as usize * 2 * n];
        let mask = CreateBitmap(size as i32, size as i32, 1, 1, Some(mask_bits.as_ptr() as *const _));
        let info = ICONINFO { fIcon: false.into(), xHotspot: hx, yHotspot: hy, hbmMask: mask, hbmColor: color };
        let cursor = CreateIconIndirect(&info).ok().map(|h| HCURSOR(h.0));
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        cursor
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const N: usize = 5;

    /// A 5×5 cursor drawn over black and white: an inverting plus in the middle, one
    /// opaque red pixel and one half-transparent green pixel in the corners.
    fn sample() -> (Vec<u32>, Vec<u32>) {
        let mut b = vec![0x00_0000u32; N * N];
        let mut w = vec![0xFF_FFFFu32; N * N];
        for (x, y) in [(2, 1), (1, 2), (2, 2), (3, 2), (2, 3)] {
            b[y * N + x] = 0xFF_FFFF;
            w[y * N + x] = 0x00_0000;
        }
        b[0] = 0xFF_0000;
        w[0] = 0xFF_0000;
        b[N * N - 1] = 0x00_8000; // green 255 at alpha 128, premultiplied
        w[N * N - 1] = 0x7F_FF7F;
        (b, w)
    }

    #[test]
    fn inverting_pixels_turn_white() {
        let (b, w) = sample();
        let px = lighten(&b, &w, N);
        for (x, y) in [(2, 1), (1, 2), (2, 2), (3, 2), (2, 3)] {
            assert_eq!(px[y * N + x], WHITE, "({x},{y})");
        }
    }

    #[test]
    fn soft_edge_surrounds_the_core_only() {
        let (b, w) = sample();
        let px = lighten(&b, &w, N);
        for (x, y) in [(1, 1), (3, 1), (1, 3), (3, 3), (2, 0), (0, 2), (4, 2), (2, 4)] {
            assert_eq!(px[y * N + x], EDGE, "({x},{y})");
        }
        assert_eq!(px[4], 0, "far from the core stays transparent");
        assert_eq!(px[N * (N - 1)], 0, "far from the core stays transparent");
    }

    #[test]
    fn coloured_pixels_are_kept() {
        let (b, w) = sample();
        let px = lighten(&b, &w, N);
        assert_eq!(px[0], 0xFFFF_0000, "opaque red");
        let g = px[N * N - 1];
        assert_eq!(g >> 24, 128, "half alpha");
        assert!((g >> 8 & 0xFF) >= 254, "green un-premultiplied: {g:08X}");
    }

    #[test]
    fn size_follows_scale_and_pointer_setting() {
        assert_eq!(cursor_size(32, 1.0), 32);
        assert_eq!(cursor_size(32, 1.5), 48);
        assert_eq!(cursor_size(48, 2.0), 96);
        assert_eq!(cursor_size(256, 3.0), 256);
    }
}
