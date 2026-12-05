//! Draws the recorded pointer into BGRA pixels: the mouse cursor and click highlights.
//!
//! Desktop Duplication delivers the cursor separately from the screen image, in one of three
//! forms; all three are applied exactly as Windows draws them, including the inverting (XOR)
//! parts of text and resize cursors. A click shows as a ring that grows and fades at the hot
//! spot, under the cursor. Used by the editor preview (on a small patch around the pointer) and
//! by the export (whole frames).

use crate::recfile::{Click, Cursor, CursorShape, PixRect, Recording, NO_SHAPE};

const MONOCHROME: u32 = 1;
const COLOR: u32 = 2;
const MASKED_COLOR: u32 = 4;

/// What is drawn over the recorded pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Pointer {
    pub cursor: bool,
    /// Click highlights.
    pub clicks: bool,
}

/// How long a click highlight shows.
pub const CLICK_US: u64 = 500_000;
/// Ring radius at the press and at the end, and its line width (96-DPI pixels).
const RING_R0: f32 = 6.0;
const RING_R1: f32 = 22.0;
const RING_W: f32 = 3.0;
/// Ring colours (BGR): the app's accent for the primary button, amber for the secondary.
const PRIMARY: [u8; 3] = [0xF1, 0x66, 0x63];
const SECONDARY: [u8; 3] = [0x0A, 0x9F, 0xFF];

/// The clicks whose highlight shows at `t`.
pub fn clicks_at(rec: &Recording, t: u64) -> &[Click] {
    active(&rec.clicks, t)
}

/// The clicks (in time order) whose highlight shows at `t`.
fn active(c: &[Click], t: u64) -> &[Click] {
    let end = c.partition_point(|k| k.t_us <= t);
    let start = c[..end].partition_point(|k| k.t_us + CLICK_US <= t);
    &c[start..end]
}

/// Tells apart moments that show the same recorded frame: the time while a click highlight
/// is running (it changes every moment), nothing otherwise.
pub fn anim_key(rec: &Recording, t: u64, p: Pointer) -> Option<u64> {
    (p.clicks && !clicks_at(rec, t).is_empty()).then_some(t)
}

fn cursor_of(rec: &Recording, i: usize) -> Option<(&CursorShape, Cursor)> {
    let c = rec.frames.get(i)?.cursor;
    if !c.visible || c.shape == NO_SHAPE {
        return None;
    }
    Some((rec.shapes.get(c.shape as usize)?, c))
}

/// Region pixels the pointer covers at frame `i`, time `t` (clipped to the recording): one
/// box per ring and one for the cursor, those that overlap merged, so the boxes never
/// overlap and a ring left behind by a moving cursor isn't joined to it in one big box.
pub fn pointer_boxes(rec: &Recording, i: usize, t: u64, p: Pointer) -> Vec<PixRect> {
    let mut boxes = Vec::new();
    let mut add = |x0: i32, y0: i32, x1: i32, y1: i32| {
        let (x0, y0, x1, y1) = (x0.max(0), y0.max(0), x1.min(rec.w as i32), y1.min(rec.h as i32));
        if x1 > x0 && y1 > y0 {
            boxes.push(PixRect::new(x0 as usize, y0 as usize, (x1 - x0) as usize, (y1 - y0) as usize));
        }
    };
    if p.clicks {
        let e = ring_reach(rec.scale);
        for c in clicks_at(rec, t) {
            add(c.x - e, c.y - e, c.x + e + 1, c.y + e + 1);
        }
    }
    if p.cursor {
        if let Some((shape, c)) = cursor_of(rec, i) {
            let (sw, sh) = size(shape);
            add(c.x, c.y, c.x + sw, c.y + sh);
        }
    }
    merge_overlapping(boxes)
}

/// Merges boxes that overlap until none do.
fn merge_overlapping(mut boxes: Vec<PixRect>) -> Vec<PixRect> {
    let overlap = |a: &PixRect, b: &PixRect| a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
    let mut i = 0;
    while i < boxes.len() {
        match (i + 1..boxes.len()).find(|&j| overlap(&boxes[i], &boxes[j])) {
            Some(j) => {
                let (a, b) = (boxes[i], boxes.remove(j));
                let (x0, y0) = (a.x.min(b.x), a.y.min(b.y));
                let (x1, y1) = ((a.x + a.w).max(b.x + b.w), (a.y + a.h).max(b.y + b.h));
                boxes[i] = PixRect::new(x0, y0, x1 - x0, y1 - y0);
                i = 0; // the grown box may now overlap an earlier one
            }
            None => i += 1,
        }
    }
    boxes
}

/// Draws the pointer at frame `i`, time `t` (click highlights, the cursor on top) into `img`,
/// a `w` × `h` image whose top-left is region pixel (`ox`, `oy`).
#[allow(clippy::too_many_arguments)]
pub fn draw_pointer(rec: &Recording, i: usize, t: u64, p: Pointer, img: &mut [u8], w: usize, h: usize, ox: i32, oy: i32) {
    if p.clicks {
        for c in clicks_at(rec, t) {
            draw_click(c, t - c.t_us, rec.scale, img, w, h, ox, oy);
        }
    }
    if p.cursor {
        if let Some((shape, c)) = cursor_of(rec, i) {
            draw(shape, c.x - ox, c.y - oy, img, w, h);
        }
    }
}

/// How far a ring reaches from its centre at most, in pixels.
fn ring_reach(scale: f32) -> i32 {
    ((RING_R1 + RING_W) * scale + 3.0).ceil() as i32
}

/// One click highlight, `age` microseconds after the press: a ring that grows and fades, with
/// a dark edge so it reads on light and dark content alike, over a fading fill.
#[allow(clippy::too_many_arguments)]
fn draw_click(c: &Click, age: u64, scale: f32, img: &mut [u8], w: usize, h: usize, ox: i32, oy: i32) {
    let p = (age as f32 / CLICK_US as f32).clamp(0.0, 1.0);
    let fade = 1.0 - p;
    let r = (RING_R0 + (RING_R1 - RING_R0) * (1.0 - fade * fade * fade)) * scale;
    let half = RING_W * scale * 0.5;
    let edge = half + 1.5 * scale;
    let color = if c.secondary { SECONDARY } else { PRIMARY };
    let (cx, cy) = ((c.x - ox) as f32 + 0.5, (c.y - oy) as f32 + 0.5);
    let e = ring_reach(scale);
    let (x0, x1) = ((c.x - ox - e).max(0), (c.x - ox + e + 1).min(w as i32));
    let (y0, y1) = ((c.y - oy - e).max(0), (c.y - oy + e + 1).min(h as i32));
    for y in y0..y1 {
        for x in x0..x1 {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            let from_ring = (d - r).abs();
            let fill = (r - d + 0.5).clamp(0.0, 1.0) * 0.28 * fade * fade;
            let dark = (edge + 0.5 - from_ring).clamp(0.0, 1.0) * 0.35 * fade;
            let ring = (half + 0.5 - from_ring).clamp(0.0, 1.0) * 0.9 * fade;
            if fill + dark + ring <= 0.0 {
                continue;
            }
            let o = (y as usize * w + x as usize) * 4;
            let px = &mut img[o..o + 4];
            blend(px, color, fill);
            blend(px, [0, 0, 0], dark);
            blend(px, color, ring);
        }
    }
}

fn blend(px: &mut [u8], c: [u8; 3], a: f32) {
    if a <= 0.0 {
        return;
    }
    for k in 0..3 {
        px[k] = (px[k] as f32 * (1.0 - a) + c[k] as f32 * a + 0.5) as u8;
    }
}

/// Visible size of a shape in pixels (a monochrome shape stores two masks stacked).
pub fn size(shape: &CursorShape) -> (i32, i32) {
    let h = if shape.kind == MONOCHROME { shape.h / 2 } else { shape.h };
    (shape.w as i32, h as i32)
}

/// Draws `shape` with its top-left at (`x`, `y`) into `img` (`w` × `h`, top-down BGRA,
/// opaque). Parts outside the image are clipped.
pub fn draw(shape: &CursorShape, x: i32, y: i32, img: &mut [u8], w: usize, h: usize) {
    let (sw, sh) = size(shape);
    let pitch = shape.pitch as usize;
    let data = &shape.data;
    for sy in 0..sh {
        let dy = y + sy;
        if dy < 0 || dy >= h as i32 {
            continue;
        }
        for sx in 0..sw {
            let dx = x + sx;
            if dx < 0 || dx >= w as i32 {
                continue;
            }
            let d = (dy as usize * w + dx as usize) * 4;
            let px = &mut img[d..d + 4];
            match shape.kind {
                MONOCHROME => {
                    let (byte, bit) = (sx as usize / 8, 0x80u8 >> (sx % 8));
                    let and_i = sy as usize * pitch + byte;
                    let xor_i = (sy as usize + sh as usize) * pitch + byte;
                    let (Some(&a), Some(&x_)) = (data.get(and_i), data.get(xor_i)) else { continue };
                    let and = a & bit != 0;
                    let xor = x_ & bit != 0;
                    for c in &mut px[..3] {
                        let v = if and { *c } else { 0 };
                        *c = if xor { v ^ 0xFF } else { v };
                    }
                }
                COLOR => {
                    let s = sy as usize * pitch + sx as usize * 4;
                    let Some(src) = data.get(s..s + 4) else { continue };
                    let a = src[3] as u32;
                    for c in 0..3 {
                        px[c] = ((src[c] as u32 * a + px[c] as u32 * (255 - a) + 127) / 255) as u8;
                    }
                }
                MASKED_COLOR => {
                    let s = sy as usize * pitch + sx as usize * 4;
                    let Some(src) = data.get(s..s + 4) else { continue };
                    if src[3] == 0 {
                        px[..3].copy_from_slice(&src[..3]);
                    } else {
                        for c in 0..3 {
                            px[c] ^= src[c];
                        }
                    }
                }
                _ => return,
            }
            px[3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(w: usize, h: usize, v: u8) -> Vec<u8> {
        let mut i = vec![v; w * h * 4];
        for p in i.as_chunks_mut::<4>().0 {
            p[3] = 255;
        }
        i
    }

    fn px(i: &[u8], w: usize, x: usize, y: usize) -> [u8; 4] {
        let o = (y * w + x) * 4;
        [i[o], i[o + 1], i[o + 2], i[o + 3]]
    }

    #[test]
    fn monochrome_and_xor() {
        // 8×2 visible: row 0 = transparent / black / white / inverted pairs; row 1 all transparent.
        // AND mask rows then XOR mask rows, pitch 1 byte.
        let and = [0b1100_0011u8, 0xFF];
        let xor = [0b0011_0011u8, 0x00];
        let shape = CursorShape { kind: MONOCHROME, w: 8, h: 4, pitch: 1, hot_x: 0, hot_y: 0, data: [and, xor].concat() };
        assert_eq!(size(&shape), (8, 2));
        let mut i = img(10, 3, 100);
        draw(&shape, 1, 0, &mut i, 10, 3);
        assert_eq!(px(&i, 10, 1, 0), [100, 100, 100, 255]); // and=1 xor=0: transparent
        assert_eq!(px(&i, 10, 3, 0), [255, 255, 255, 255]); // and=0 xor=1: white
        assert_eq!(px(&i, 10, 5, 0), [0, 0, 0, 255]); // and=0 xor=0: black
        assert_eq!(px(&i, 10, 7, 0), [155, 155, 155, 255]); // and=1 xor=1: inverted
        assert_eq!(px(&i, 10, 3, 1), [100, 100, 100, 255]);
        assert_eq!(px(&i, 10, 0, 0), [100, 100, 100, 255]); // left of the cursor: untouched
    }

    #[test]
    fn color_alpha_blend_and_clip() {
        let mut data = Vec::new();
        for a in [0u8, 128, 255, 255] {
            data.extend_from_slice(&[200, 0, 0, a]);
        }
        let shape = CursorShape { kind: COLOR, w: 2, h: 2, pitch: 8, hot_x: 0, hot_y: 0, data };
        let mut i = img(3, 3, 0);
        draw(&shape, 1, 1, &mut i, 3, 3);
        assert_eq!(px(&i, 3, 1, 1), [0, 0, 0, 255]);
        assert_eq!(px(&i, 3, 2, 1), [100, 0, 0, 255]);
        assert_eq!(px(&i, 3, 1, 2), [200, 0, 0, 255]);
        // Partly off the image: no panic, visible part drawn.
        draw(&shape, -1, -1, &mut i, 3, 3);
        assert_eq!(px(&i, 3, 0, 0), [200, 0, 0, 255]);
    }

    #[test]
    fn overlapping_boxes_merge_apart_ones_stay() {
        let b = |x, y, w, h| PixRect::new(x, y, w, h);
        let apart = merge_overlapping(vec![b(0, 0, 10, 10), b(50, 50, 10, 10)]);
        assert_eq!(apart.len(), 2);
        let touching_edges = merge_overlapping(vec![b(0, 0, 10, 10), b(10, 0, 10, 10)]);
        assert_eq!(touching_edges.len(), 2, "sharing an edge is not overlapping");
        // A chain: the third only overlaps the merge of the first two.
        let chain = merge_overlapping(vec![b(0, 0, 10, 10), b(30, 0, 10, 10), b(5, 5, 30, 2)]);
        assert_eq!(chain, vec![b(0, 0, 40, 10)]);
    }

    #[test]
    fn a_click_shows_for_its_duration() {
        let at = |t_us| Click { t_us, x: 0, y: 0, secondary: false };
        let clicks = [at(100), at(200_000), at(900_000)];
        assert!(active(&clicks, 99).is_empty());
        assert_eq!(active(&clicks, 100), &clicks[..1]);
        assert_eq!(active(&clicks, 300_000), &clicks[..2]);
        assert_eq!(active(&clicks, 100 + CLICK_US), &clicks[1..2], "ends after CLICK_US");
        assert!(active(&clicks, 200_000 + CLICK_US).is_empty());
        assert_eq!(active(&clicks, 900_000), &clicks[2..]);
    }

    #[test]
    fn click_ring_grows_fades_and_clips() {
        let (w, h) = (80usize, 60usize);
        let c = Click { t_us: 0, x: 40, y: 30, secondary: false };
        // At the press: the ring sits RING_R0 from the hot spot, in the primary colour.
        let mut i = img(w, h, 255);
        draw_click(&c, 0, 1.0, &mut i, w, h, 0, 0);
        let on = px(&i, w, 40 + RING_R0 as usize, 30);
        assert!(on[0] > on[2] + 80, "primary ring is blue: {on:?}");
        assert_eq!(px(&i, w, 40 + RING_R1 as usize + 6, 30), [255, 255, 255, 255], "nothing beyond the ring");
        // Later: further out and fainter; the secondary button is amber.
        let mut j = img(w, h, 255);
        let late = Click { secondary: true, ..c };
        draw_click(&late, CLICK_US * 3 / 4, 1.0, &mut j, w, h, 0, 0);
        let r = (RING_R0 + (RING_R1 - RING_R0) * (1.0 - 0.25f32.powi(3))).round() as usize;
        let on = px(&j, w, 40 + r, 30);
        assert!(on[2] > on[0] + 40 && on[0] > 150, "faded amber ring: {on:?}");
        let inner = px(&j, w, 40 + RING_R0 as usize - 2, 30);
        assert!(inner[..3].iter().all(|&v| v >= 245), "inside: only the faint fill, no ring: {inner:?}");
        // Fully faded at the end, and a ring at the edge of a patch is clipped, not a panic.
        let mut k = img(w, h, 255);
        draw_click(&c, CLICK_US, 1.0, &mut k, w, h, 0, 0);
        assert!(k.iter().all(|&v| v == 255));
        draw_click(&c, 0, 2.0, &mut k, 10, 10, 35, 25);
    }

    #[test]
    fn masked_color_copy_and_xor() {
        let data = vec![10, 20, 30, 0, 0xFF, 0xFF, 0xFF, 0xFF];
        let shape = CursorShape { kind: MASKED_COLOR, w: 2, h: 1, pitch: 8, hot_x: 0, hot_y: 0, data };
        let mut i = img(2, 1, 50);
        draw(&shape, 0, 0, &mut i, 2, 1);
        assert_eq!(px(&i, 2, 0, 0), [10, 20, 30, 255]);
        assert_eq!(px(&i, 2, 1, 0), [205, 205, 205, 255]);
    }
}
