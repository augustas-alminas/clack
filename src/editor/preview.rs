//! The editor's preview image: one GPU bitmap the size of the recording, kept in step with the
//! player. Showing a frame uploads only the rectangles that changed, then restores the patch
//! under the previous pointer and draws the pointer (cursor and click highlights) on a small
//! patch (exactly, including the inverting cursor types), so playback costs little more than
//! the changes themselves.

use std::sync::Arc;

use windows::core::Result;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_U;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;

use crate::cursor::{self, Pointer};
use crate::gfx::Gfx;
use crate::recfile::{PixRect, Player, Recording};

/// More changed rectangles than this are uploaded as their bounding box.
const MAX_UPLOADS: usize = 32;

pub struct Preview {
    player: Player<Arc<Recording>>,
    bitmap: Option<ID2D1Bitmap1>,
    /// Frame index, pointer setting and highlight moment the bitmap currently shows.
    shown: Option<(usize, Pointer, Option<u64>)>,
    /// Where the pointer was drawn on the bitmap (to restore from the canvas).
    pointer_patch: Vec<PixRect>,
    patch: Vec<u8>,
    /// Last `show`: time spent decoding and uploading (microseconds).
    pub decode_us: u32,
    pub upload_us: u32,
}

impl Preview {
    pub fn new(rec: Arc<Recording>) -> Preview {
        Preview { player: Player::new(rec), bitmap: None, shown: None, pointer_patch: Vec::new(), patch: Vec::new(), decode_us: 0, upload_us: 0 }
    }

    pub fn recording(&self) -> &Recording {
        self.player.recording()
    }

    pub fn bitmap(&self) -> Option<&ID2D1Bitmap1> {
        self.bitmap.as_ref()
    }

    /// The device was lost: the bitmap is rebuilt on the next `show`.
    pub fn reset_device(&mut self) {
        self.bitmap = None;
        self.shown = None;
        self.pointer_patch.clear();
    }

    /// Brings the bitmap to frame `i` at time `at`, with the pointer `p` asks for. Returns
    /// whether it changed.
    pub fn show(&mut self, g: &Gfx, i: usize, at: u64, p: Pointer) -> Result<bool> {
        let key = (i, p, cursor::anim_key(self.recording(), at, p));
        if self.shown == Some(key) && self.bitmap.is_some() {
            return Ok(false);
        }
        let t = std::time::Instant::now();
        let changed = self.player.seek(i).map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string()))?;
        self.decode_us = t.elapsed().as_micros() as u32;
        let t = std::time::Instant::now();
        let (w, h) = (self.recording().w, self.recording().h);
        let mut uploads: Vec<PixRect> = Vec::new();
        if self.bitmap.is_none() {
            self.bitmap = Some(g.bitmap_bgrx(w as u32, h as u32, &self.player.canvas, (w * 4) as u32)?);
        } else {
            uploads.extend(changed);
        }
        uploads.append(&mut self.pointer_patch);
        if uploads.len() > MAX_UPLOADS {
            let b = uploads.iter().fold(uploads[0], |a, r| union(a, *r));
            uploads = vec![b];
        }
        let bmp = self.bitmap.clone().expect("bitmap");
        for r in &uploads {
            upload(&bmp, &self.player.canvas, w, *r)?;
        }

        // Pointer: drawn into copies of the canvas under it, uploaded as small patches.
        let rec = self.player.recording();
        for r in cursor::pointer_boxes(rec, i, at, p) {
            self.patch.clear();
            for y in r.y..r.y + r.h {
                let o = (y * w + r.x) * 4;
                self.patch.extend_from_slice(&self.player.canvas[o..o + r.w * 4]);
            }
            cursor::draw_pointer(rec, i, at, p, &mut self.patch, r.w, r.h, r.x as i32, r.y as i32);
            copy_to(&bmp, &self.patch, r)?;
            self.pointer_patch.push(r);
        }
        self.shown = Some(key);
        self.upload_us = t.elapsed().as_micros() as u32;
        Ok(true)
    }
}

fn union(a: PixRect, b: PixRect) -> PixRect {
    let (x0, y0) = (a.x.min(b.x), a.y.min(b.y));
    let (x1, y1) = ((a.x + a.w).max(b.x + b.w), (a.y + a.h).max(b.y + b.h));
    PixRect::new(x0, y0, x1 - x0, y1 - y0)
}

/// Uploads rectangle `r` of `src` (a `w`-wide BGRA image) to the same place in `bmp`.
fn upload(bmp: &ID2D1Bitmap1, src: &[u8], w: usize, r: PixRect) -> Result<()> {
    if r.w == 0 || r.h == 0 {
        return Ok(());
    }
    let dst = D2D_RECT_U { left: r.x as u32, top: r.y as u32, right: (r.x + r.w) as u32, bottom: (r.y + r.h) as u32 };
    let o = (r.y * w + r.x) * 4;
    unsafe { bmp.CopyFromMemory(Some(&dst), src[o..].as_ptr() as *const _, (w * 4) as u32) }
}

/// Uploads a tightly packed `r.w` × `r.h` image to rectangle `r` of `bmp`.
fn copy_to(bmp: &ID2D1Bitmap1, px: &[u8], r: PixRect) -> Result<()> {
    let dst = D2D_RECT_U { left: r.x as u32, top: r.y as u32, right: (r.x + r.w) as u32, bottom: (r.y + r.h) as u32 };
    unsafe { bmp.CopyFromMemory(Some(&dst), px.as_ptr() as *const _, (r.w * 4) as u32) }
}
