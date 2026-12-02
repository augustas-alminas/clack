//! Procedural app icon for Clack (sharp crop brackets and square center mark).
//! Shared between `build.rs` (producing the multi-size `.ico` embedded in `clack.exe`)
//! and the runtime (`tray.rs`, producing a pixel-exact tray icon for the current DPI).
//! Pure `std`, zero external dependencies.

#![allow(dead_code)]

const OUTER_BG: [f32; 3] = hex(0x100F12);
const INNER_BG: [f32; 3] = hex(0x1D1C20);
const INNER_LINE: [f32; 3] = hex(0x312F34);
const INK: [f32; 3] = hex(0xF4F2FA);
const ACCENT: [f32; 3] = hex(0xD6C9F0);

/// Renders the Clack icon at `size`×`size` and returns straight (non-premultiplied) RGBA8 pixels.
pub fn render_icon_rgba(size: u32) -> Vec<u8> {
    let n = size as usize;
    let ss: usize = if size <= 48 { 6 } else if size <= 128 { 3 } else { 2 };
    let mut out = vec![0u8; n * n * 4];
    let px = 1.0 / size as f32;
    let sub = px / ss as f32;
    for py in 0..n {
        for pxi in 0..n {
            let mut acc = [0f32; 4];
            for sy in 0..ss {
                for sx in 0..ss {
                    let x = pxi as f32 * px + (sx as f32 + 0.5) * sub;
                    let y = py as f32 * px + (sy as f32 + 0.5) * sub;
                    let c = shade(x, y, sub);
                    for i in 0..4 {
                        acc[i] += c[i];
                    }
                }
            }
            let k = 1.0 / (ss * ss) as f32;
            let a = acc[3] * k;
            let o = (py * n + pxi) * 4;
            if a > 0.0 {
                out[o] = to8(acc[0] * k / a);
                out[o + 1] = to8(acc[1] * k / a);
                out[o + 2] = to8(acc[2] * k / a);
            }
            out[o + 3] = to8(a);
        }
    }
    out
}

const fn hex(c: u32) -> [f32; 3] {
    [
        ((c >> 16) & 0xFF) as f32 / 255.0,
        ((c >> 8) & 0xFF) as f32 / 255.0,
        (c & 0xFF) as f32 / 255.0,
    ]
}

fn to8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

fn cov(d: f32, aa: f32) -> f32 {
    (0.5 - d / aa).clamp(0.0, 1.0)
}

fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn sd_round_rect(x: f32, y: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = (x - cx).abs() - (hw - r);
    let qy = (y - cy).abs() - (hh - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

fn sd_box(x: f32, y: f32, cx: f32, cy: f32, hw: f32, hh: f32) -> f32 {
    let dx = (x - cx).abs() - hw;
    let dy = (y - cy).abs() - hh;
    (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() + dx.max(dy).min(0.0)
}

/// Axis-aligned square-capped bar from `(ax, ay)` to `(bx, by)` with half stroke width `hw`.
fn sd_bar(x: f32, y: f32, ax: f32, ay: f32, bx: f32, by: f32, hw: f32) -> f32 {
    let cx = 0.5 * (ax + bx);
    let cy = 0.5 * (ay + by);
    let hx = 0.5 * (bx - ax).abs() + hw;
    let hy = 0.5 * (by - ay).abs() + hw;
    sd_box(x, y, cx, cy, hx, hy)
}

/// Returns premultiplied RGBA for a sample point in unit space (normalized 512×512 coordinates).
fn shade(x: f32, y: f32, aa: f32) -> [f32; 4] {
    // Outer tile (512×512, rx=96) + inset panel (472×472, rx=76, 8px border).
    let outer_d = sd_round_rect(x, y, 0.5, 0.5, 0.5, 0.5, 96.0 / 512.0);
    let outer_a = cov(outer_d, aa);
    if outer_a <= 0.0 {
        return [0.0; 4];
    }
    let mut rgb = OUTER_BG;

    let inner_d = sd_round_rect(x, y, 0.5, 0.5, 236.0 / 512.0, 236.0 / 512.0, 76.0 / 512.0);
    let border_half = 4.0 / 512.0;
    rgb = mix3(rgb, INNER_LINE, cov(inner_d - border_half, aa));
    rgb = mix3(rgb, INNER_BG, cov(inner_d + border_half, aa));

    // Sharp mitered crop brackets (36/512 stroke width, square ends).
    let hw = 18.0 / 512.0;
    let tl_v = sd_bar(x, y, 132.0 / 512.0, 132.0 / 512.0, 132.0 / 512.0, 256.0 / 512.0, hw);
    let tl_h = sd_bar(x, y, 132.0 / 512.0, 132.0 / 512.0, 256.0 / 512.0, 132.0 / 512.0, hw);
    let br_v = sd_bar(x, y, 380.0 / 512.0, 256.0 / 512.0, 380.0 / 512.0, 380.0 / 512.0, hw);
    let br_h = sd_bar(x, y, 256.0 / 512.0, 380.0 / 512.0, 380.0 / 512.0, 380.0 / 512.0, hw);
    let brackets = tl_v.min(tl_h).min(br_v).min(br_h);
    rgb = mix3(rgb, INK, cov(brackets, aa));

    // Centered square shutter/capture mark (76×76 in 512 space).
    let sq = sd_box(x, y, 0.5, 0.5, 38.0 / 512.0, 38.0 / 512.0);
    rgb = mix3(rgb, ACCENT, cov(sq, aa));

    [rgb[0] * outer_a, rgb[1] * outer_a, rgb[2] * outer_a, outer_a]
}
