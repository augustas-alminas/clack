//! Filmstrip thumbnails for the editor's timeline, built on a worker thread: the recording is
//! decoded forward once (cheap: only changes are applied) and a downscaled copy is kept at
//! evenly spaced times. Each finished thumbnail is posted to the editor window.

use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::recfile::{Player, Recording};

/// One thumbnail: its slot, size and top-down BGRA pixels.
pub struct Thumb {
    pub index: usize,
    pub w: u32,
    pub h: u32,
    pub bgra: Vec<u8>,
}

/// Starts building `count` thumbnails `height` pixels high. `notify` gets `msg` after each one.
pub fn spawn(rec: Arc<Recording>, count: usize, height: u32, notify: HWND, msg: u32) -> Receiver<Thumb> {
    let (tx, rx) = channel();
    let hwnd = notify.0 as isize;
    let _ = std::thread::Builder::new().name("clack thumbnails".into()).spawn(move || {
        // Background work: low priority and two decode threads, so playback keeps the CPU.
        unsafe {
            use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
        let mut p = Player::new(rec.clone());
        p.set_threads(2);
        let th = height.max(1);
        let tw = ((rec.w as f32 * th as f32 / rec.h.max(1) as f32).round() as u32).max(1);
        for i in 0..count {
            let t = (rec.end_us as f64 * (i as f64 + 0.5) / count as f64) as u64;
            if p.seek(rec.frame_at(t)).is_err() {
                return;
            }
            let bgra = downscale(&p.canvas, rec.w, rec.h, tw, th);
            if tx.send(Thumb { index: i, w: tw, h: th, bgra }).is_err() {
                return; // editor closed
            }
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), msg, WPARAM(0), LPARAM(0));
            }
        }
    });
    rx
}

/// Box-filter downscale of top-down BGRA (`w` × `h`) to `tw` × `th` (opaque output). Samples a
/// grid of at most 4×4 points per output pixel, which is plenty for a filmstrip.
pub fn downscale(src: &[u8], w: usize, h: usize, tw: u32, th: u32) -> Vec<u8> {
    let (tw, th) = (tw as usize, th as usize);
    let mut out = vec![0u8; tw * th * 4];
    if w == 0 || h == 0 {
        return out;
    }
    for ty in 0..th {
        let y0 = ty * h / th;
        let y1 = ((ty + 1) * h / th).max(y0 + 1).min(h);
        let ys = ((y1 - y0) / 4).max(1);
        for tx in 0..tw {
            let x0 = tx * w / tw;
            let x1 = ((tx + 1) * w / tw).max(x0 + 1).min(w);
            let xs = ((x1 - x0) / 4).max(1);
            let (mut acc, mut n) = ([0u32; 3], 0u32);
            for y in (y0..y1).step_by(ys) {
                for x in (x0..x1).step_by(xs) {
                    let o = (y * w + x) * 4;
                    for c in 0..3 {
                        acc[c] += src[o + c] as u32;
                    }
                    n += 1;
                }
            }
            let d = (ty * tw + tx) * 4;
            for c in 0..3 {
                out[d + c] = (acc[c] / n.max(1)) as u8;
            }
            out[d + 3] = 255;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downscale_averages() {
        // 4×2 image: left half black, right half white → 2×1: black, white.
        let mut src = vec![0u8; 4 * 2 * 4];
        for y in 0..2 {
            for x in 2..4 {
                let o = (y * 4 + x) * 4;
                src[o..o + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        let out = downscale(&src, 4, 2, 2, 1);
        assert_eq!(&out[0..4], &[0, 0, 0, 255]);
        assert_eq!(&out[4..8], &[255, 255, 255, 255]);
    }
}
