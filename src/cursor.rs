//! Draws a recorded mouse cursor into BGRA pixels. Desktop Duplication delivers the pointer
//! separately from the screen image, in one of three forms; all three are applied exactly as
//! Windows draws them, including the inverting (XOR) parts of text and resize cursors. Used by
//! the editor preview (on a small patch around the cursor) and by the export (whole frames).

use crate::recfile::CursorShape;

const MONOCHROME: u32 = 1;
const COLOR: u32 = 2;
const MASKED_COLOR: u32 = 4;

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
    fn masked_color_copy_and_xor() {
        let data = vec![10, 20, 30, 0, 0xFF, 0xFF, 0xFF, 0xFF];
        let shape = CursorShape { kind: MASKED_COLOR, w: 2, h: 1, pitch: 8, hot_x: 0, hot_y: 0, data };
        let mut i = img(2, 1, 50);
        draw(&shape, 0, 0, &mut i, 2, 1);
        assert_eq!(px(&i, 2, 0, 0), [10, 20, 30, 255]);
        assert_eq!(px(&i, 2, 1, 0), [205, 205, 205, 255]);
    }
}
