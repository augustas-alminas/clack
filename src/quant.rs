//! Color quantization for GIF export. Each frame gets its own palette of at most 256 colors.
//!
//! Frames with few colors (most screen content: flat UI, grayscale-smoothed text) keep their
//! exact colors. The rest go through Wu's quantizer (variance-minimizing box cuts on a 5-bit
//! histogram; the colors are exact means of the pixels in each box) and are mapped to the
//! nearest palette color. Smooth content (photos, video, gradients) is ordered-dithered, which
//! stays still from frame to frame and compresses better than error diffusion; flat UI is not
//! dithered, where dithering would only add noise around text.
//!
//! Pixels with alpha 0 are "unchanged" and get the transparent index.

/// One frame's indexed pixels.
pub struct Indexed {
    /// RGB triples (at most 256).
    pub palette: Vec<u8>,
    pub transparent: Option<u8>,
    pub indices: Vec<u8>,
    /// The colors are exact (no quantization).
    pub exact: bool,
    pub dithered: bool,
}

/// Scratch space reused across frames by one thread.
pub struct Scratch {
    /// Nearest palette entry per 6:6:6 color cell: (`gen` << 8) | index.
    near: Vec<u32>,
    gen: u32,
    wu: Option<Box<Moments>>,
}

impl Default for Scratch {
    fn default() -> Scratch {
        Scratch { near: vec![0; 1 << 18], gen: 0, wu: None }
    }
}

/// Quantizes `px` (`w` × `h` BGRA; alpha 0 = transparent). `x0`, `y0`: where the pixels sit in
/// the whole picture, so the dither pattern lines up between frames that cover different boxes.
pub fn quantize(px: &[u8], w: usize, h: usize, x0: usize, y0: usize, s: &mut Scratch) -> Indexed {
    let n = w * h;
    let has_t = px.as_chunks::<4>().0.iter().take(n).any(|p| p[3] == 0);
    let max = if has_t { 255 } else { 256 };
    if let Some(out) = exact(px, n, max, has_t) {
        return out;
    }
    let pal = wu(px, n, max, s);
    let dither = smooth(px, w, h);
    map(px, w, h, x0, y0, pal, dither, has_t, s)
}

// ---------------------------------------------------------------------------- exact colors

/// Frames with at most `max` colors: palette in first-seen order, indices exact.
fn exact(px: &[u8], n: usize, max: usize, has_t: bool) -> Option<Indexed> {
    const SLOTS: usize = 1024;
    let mut keys = [0u32; SLOTS]; // 0 = empty, else 0x0100_0000 | rgb
    let mut vals = [0u8; SLOTS];
    let mut palette: Vec<u8> = Vec::with_capacity(max * 3);
    let mut indices = Vec::with_capacity(n);
    let (mut last_key, mut last_idx) = (u32::MAX, 0u8);
    let mut count = 0usize;
    for p in px.as_chunks::<4>().0.iter().take(n) {
        if p[3] == 0 {
            indices.push(255); // the transparent index, fixed below
            continue;
        }
        let key = 0x0100_0000 | (p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32;
        if key == last_key {
            indices.push(last_idx);
            continue;
        }
        let mut slot = (key.wrapping_mul(0x9E37_79B1) >> 22) as usize;
        let idx = loop {
            if keys[slot] == key {
                break vals[slot];
            }
            if keys[slot] == 0 {
                if count == max {
                    return None;
                }
                keys[slot] = key;
                vals[slot] = count as u8;
                palette.extend_from_slice(&[p[2], p[1], p[0]]);
                count += 1;
                break (count - 1) as u8;
            }
            slot = (slot + 1) & (SLOTS - 1);
        };
        last_key = key;
        last_idx = idx;
        indices.push(idx);
    }
    let transparent = has_t.then(|| {
        let t = count as u8; // count <= 255 here
        if t != 255 {
            for (i, p) in indices.iter_mut().zip(px.as_chunks::<4>().0) {
                if p[3] == 0 {
                    *i = t;
                }
            }
        }
        palette.extend_from_slice(&[0, 0, 0]);
        t
    });
    if palette.is_empty() {
        palette.extend_from_slice(&[0, 0, 0]);
    }
    Some(Indexed { palette, transparent, indices, exact: true, dithered: false })
}

// ---------------------------------------------------------------------------- Wu's quantizer

const SIDE: usize = 33;
const CELLS: usize = SIDE * SIDE * SIDE;

struct Moments {
    wt: Vec<i64>,
    mr: Vec<i64>,
    mg: Vec<i64>,
    mb: Vec<i64>,
    m2: Vec<f64>,
}

#[inline]
fn at(r: usize, g: usize, b: usize) -> usize {
    (r * SIDE + g) * SIDE + b
}

#[derive(Clone, Copy, Default)]
struct Cube {
    r0: usize,
    r1: usize,
    g0: usize,
    g1: usize,
    b0: usize,
    b1: usize,
    vol: usize,
}

#[derive(Clone, Copy)]
enum Dir {
    R,
    G,
    B,
}

fn vol_i(c: &Cube, m: &[i64]) -> i64 {
    m[at(c.r1, c.g1, c.b1)] - m[at(c.r1, c.g1, c.b0)] - m[at(c.r1, c.g0, c.b1)] + m[at(c.r1, c.g0, c.b0)] - m[at(c.r0, c.g1, c.b1)]
        + m[at(c.r0, c.g1, c.b0)]
        + m[at(c.r0, c.g0, c.b1)]
        - m[at(c.r0, c.g0, c.b0)]
}

fn vol_f(c: &Cube, m: &[f64]) -> f64 {
    m[at(c.r1, c.g1, c.b1)] - m[at(c.r1, c.g1, c.b0)] - m[at(c.r1, c.g0, c.b1)] + m[at(c.r1, c.g0, c.b0)] - m[at(c.r0, c.g1, c.b1)]
        + m[at(c.r0, c.g1, c.b0)]
        + m[at(c.r0, c.g0, c.b1)]
        - m[at(c.r0, c.g0, c.b0)]
}

/// The part of `vol_i` that does not depend on the box's upper bound along `d`.
fn bottom(c: &Cube, d: Dir, m: &[i64]) -> i64 {
    match d {
        Dir::R => -m[at(c.r0, c.g1, c.b1)] + m[at(c.r0, c.g1, c.b0)] + m[at(c.r0, c.g0, c.b1)] - m[at(c.r0, c.g0, c.b0)],
        Dir::G => -m[at(c.r1, c.g0, c.b1)] + m[at(c.r1, c.g0, c.b0)] + m[at(c.r0, c.g0, c.b1)] - m[at(c.r0, c.g0, c.b0)],
        Dir::B => -m[at(c.r1, c.g1, c.b0)] + m[at(c.r1, c.g0, c.b0)] + m[at(c.r0, c.g1, c.b0)] - m[at(c.r0, c.g0, c.b0)],
    }
}

/// The rest of `vol_i` with the upper bound along `d` at `pos`.
fn top(c: &Cube, d: Dir, pos: usize, m: &[i64]) -> i64 {
    match d {
        Dir::R => m[at(pos, c.g1, c.b1)] - m[at(pos, c.g1, c.b0)] - m[at(pos, c.g0, c.b1)] + m[at(pos, c.g0, c.b0)],
        Dir::G => m[at(c.r1, pos, c.b1)] - m[at(c.r1, pos, c.b0)] - m[at(c.r0, pos, c.b1)] + m[at(c.r0, pos, c.b0)],
        Dir::B => m[at(c.r1, c.g1, pos)] - m[at(c.r1, c.g0, pos)] - m[at(c.r0, c.g1, pos)] + m[at(c.r0, c.g0, pos)],
    }
}

impl Moments {
    fn new() -> Box<Moments> {
        Box::new(Moments { wt: vec![0; CELLS], mr: vec![0; CELLS], mg: vec![0; CELLS], mb: vec![0; CELLS], m2: vec![0.0; CELLS] })
    }

    fn clear(&mut self) {
        self.wt.fill(0);
        self.mr.fill(0);
        self.mg.fill(0);
        self.mb.fill(0);
        self.m2.fill(0.0);
    }

    /// Turns the histogram into cumulative moments.
    fn accumulate(&mut self) {
        for r in 1..SIDE {
            let (mut aw, mut ar, mut ag, mut ab, mut a2) = ([0i64; SIDE], [0i64; SIDE], [0i64; SIDE], [0i64; SIDE], [0f64; SIDE]);
            for g in 1..SIDE {
                let (mut lw, mut lr, mut lg, mut lb, mut l2) = (0i64, 0i64, 0i64, 0i64, 0f64);
                for b in 1..SIDE {
                    let i = at(r, g, b);
                    let j = i - SIDE * SIDE;
                    lw += self.wt[i];
                    lr += self.mr[i];
                    lg += self.mg[i];
                    lb += self.mb[i];
                    l2 += self.m2[i];
                    aw[b] += lw;
                    ar[b] += lr;
                    ag[b] += lg;
                    ab[b] += lb;
                    a2[b] += l2;
                    self.wt[i] = self.wt[j] + aw[b];
                    self.mr[i] = self.mr[j] + ar[b];
                    self.mg[i] = self.mg[j] + ag[b];
                    self.mb[i] = self.mb[j] + ab[b];
                    self.m2[i] = self.m2[j] + a2[b];
                }
            }
        }
    }

    fn var(&self, c: &Cube) -> f64 {
        let (dr, dg, db, dw) = (vol_i(c, &self.mr) as f64, vol_i(c, &self.mg) as f64, vol_i(c, &self.mb) as f64, vol_i(c, &self.wt) as f64);
        if dw <= 0.0 {
            return 0.0;
        }
        vol_f(c, &self.m2) - (dr * dr + dg * dg + db * db) / dw
    }

    /// Best cut of `c` along `d` in `first..last`: (score, position).
    fn maximize(&self, c: &Cube, d: Dir, first: usize, last: usize, whole: [i64; 4]) -> (f64, Option<usize>) {
        let base = [bottom(c, d, &self.mr), bottom(c, d, &self.mg), bottom(c, d, &self.mb), bottom(c, d, &self.wt)];
        let (mut max, mut cut) = (0.0, None);
        for i in first..last {
            let half = [base[0] + top(c, d, i, &self.mr), base[1] + top(c, d, i, &self.mg), base[2] + top(c, d, i, &self.mb), base[3] + top(c, d, i, &self.wt)];
            if half[3] == 0 {
                continue;
            }
            let rest = [whole[0] - half[0], whole[1] - half[1], whole[2] - half[2], whole[3] - half[3]];
            if rest[3] == 0 {
                continue;
            }
            let sq = |v: [i64; 4]| ((v[0] * v[0] + v[1] * v[1] + v[2] * v[2]) as f64) / v[3] as f64;
            let t = sq(half) + sq(rest);
            if t > max {
                max = t;
                cut = Some(i);
            }
        }
        (max, cut)
    }

    /// Splits `a` into `a` and `b`. False when it can't be split.
    fn cut(&self, a: &mut Cube, b: &mut Cube) -> bool {
        let whole = [vol_i(a, &self.mr), vol_i(a, &self.mg), vol_i(a, &self.mb), vol_i(a, &self.wt)];
        let (mr, cr) = self.maximize(a, Dir::R, a.r0 + 1, a.r1, whole);
        let (mg, cg) = self.maximize(a, Dir::G, a.g0 + 1, a.g1, whole);
        let (mb, cb) = self.maximize(a, Dir::B, a.b0 + 1, a.b1, whole);
        let (d, pos) = if mr >= mg && mr >= mb {
            (Dir::R, cr)
        } else if mg >= mr && mg >= mb {
            (Dir::G, cg)
        } else {
            (Dir::B, cb)
        };
        let Some(pos) = pos else { return false };
        b.r1 = a.r1;
        b.g1 = a.g1;
        b.b1 = a.b1;
        match d {
            Dir::R => {
                b.r0 = pos;
                a.r1 = pos;
                b.g0 = a.g0;
                b.b0 = a.b0;
            }
            Dir::G => {
                b.g0 = pos;
                a.g1 = pos;
                b.r0 = a.r0;
                b.b0 = a.b0;
            }
            Dir::B => {
                b.b0 = pos;
                a.b1 = pos;
                b.r0 = a.r0;
                b.g0 = a.g0;
            }
        }
        a.vol = (a.r1 - a.r0) * (a.g1 - a.g0) * (a.b1 - a.b0);
        b.vol = (b.r1 - b.r0) * (b.g1 - b.g0) * (b.b1 - b.b0);
        true
    }
}

/// At most `k` colors for the opaque pixels of `px` (RGB triples as i32).
fn wu(px: &[u8], n: usize, k: usize, s: &mut Scratch) -> Vec<[i32; 3]> {
    let m = s.wu.get_or_insert_with(Moments::new);
    m.clear();
    for p in px.as_chunks::<4>().0.iter().take(n) {
        if p[3] == 0 {
            continue;
        }
        let (r, g, b) = (p[2] as i64, p[1] as i64, p[0] as i64);
        let i = at((p[2] >> 3) as usize + 1, (p[1] >> 3) as usize + 1, (p[0] >> 3) as usize + 1);
        m.wt[i] += 1;
        m.mr[i] += r;
        m.mg[i] += g;
        m.mb[i] += b;
        m.m2[i] += (r * r + g * g + b * b) as f64;
    }
    m.accumulate();
    let mut cubes = vec![Cube::default(); k];
    cubes[0] = Cube { r0: 0, r1: SIDE - 1, g0: 0, g1: SIDE - 1, b0: 0, b1: SIDE - 1, vol: 0 };
    let mut vv = vec![0.0f64; k];
    let mut count = k;
    let mut next = 0usize;
    let mut i = 1isize;
    while (i as usize) < k {
        let iu = i as usize;
        let (lo, hi) = cubes.split_at_mut(iu);
        let (a, b) = (&mut lo[next], &mut hi[0]);
        if m.cut(a, b) {
            vv[next] = if a.vol > 1 { m.var(a) } else { 0.0 };
            vv[iu] = if b.vol > 1 { m.var(b) } else { 0.0 };
        } else {
            vv[next] = 0.0;
            i -= 1;
        }
        next = 0;
        let mut best = vv[0];
        for (j, v) in vv.iter().enumerate().take(i as usize + 1).skip(1) {
            if *v > best {
                best = *v;
                next = j;
            }
        }
        if best <= 0.0 {
            count = i as usize + 1;
            break;
        }
        i += 1;
    }
    let mut pal = Vec::with_capacity(count);
    for c in &cubes[..count] {
        let w = vol_i(c, &m.wt);
        if w > 0 {
            let avg = |v: i64| ((v + w / 2) / w).clamp(0, 255) as i32;
            pal.push([avg(vol_i(c, &m.mr)), avg(vol_i(c, &m.mg)), avg(vol_i(c, &m.mb))]);
        }
    }
    if pal.is_empty() {
        pal.push([0, 0, 0]);
    }
    pal
}

// ---------------------------------------------------------------------------- mapping

/// Whether the content is smooth (photo, video, gradient) rather than flat UI: the share of
/// horizontal neighbours that differ only slightly.
fn smooth(px: &[u8], w: usize, h: usize) -> bool {
    let (mut slight, mut total) = (0usize, 0usize);
    // Every second row is plenty.
    for y in (0..h).step_by(2) {
        let row = &px[y * w * 4..(y + 1) * w * 4];
        for x in 1..w {
            let (a, b) = (&row[(x - 1) * 4..x * 4], &row[x * 4..x * 4 + 4]);
            if a[3] == 0 || b[3] == 0 {
                continue;
            }
            total += 1;
            let d = (a[0] as i32 - b[0] as i32).abs() + (a[1] as i32 - b[1] as i32).abs() + (a[2] as i32 - b[2] as i32).abs();
            if d > 0 && d <= 24 {
                slight += 1;
            }
        }
    }
    total > 0 && slight * 10 > total * 3
}

const BAYER: [u8; 64] = [
    0, 32, 8, 40, 2, 34, 10, 42, 48, 16, 56, 24, 50, 18, 58, 26, 12, 44, 4, 36, 14, 46, 6, 38, 60, 28, 52, 20, 62, 30, 54, 22, 3, 35, 11, 43, 1, 33, 9, 41, 51, 19, 59,
    27, 49, 17, 57, 25, 15, 47, 7, 39, 13, 45, 5, 37, 63, 31, 55, 23, 61, 29, 53, 21,
];

fn nearest(pal: &[[i32; 3]], r: i32, g: i32, b: i32) -> u8 {
    let (mut best, mut bd) = (0usize, i32::MAX);
    for (i, c) in pal.iter().enumerate() {
        let (dr, dg, db) = (c[0] - r, c[1] - g, c[2] - b);
        let d = dr * dr + dg * dg + db * db;
        if d < bd {
            bd = d;
            best = i;
        }
    }
    best as u8
}

/// Dither amplitude: about the typical distance between neighbouring palette colors.
fn dither_amp(pal: &[[i32; 3]]) -> f32 {
    if pal.len() < 2 {
        return 0.0;
    }
    let mut nn: Vec<i32> = pal
        .iter()
        .enumerate()
        .map(|(i, a)| {
            pal.iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, b)| (a[0] - b[0]).pow(2) + (a[1] - b[1]).pow(2) + (a[2] - b[2]).pow(2))
                .min()
                .unwrap_or(0)
        })
        .collect();
    nn.sort_unstable();
    ((nn[nn.len() / 2] as f32).sqrt() * 0.8).clamp(4.0, 40.0)
}

#[allow(clippy::too_many_arguments)]
fn map(px: &[u8], w: usize, h: usize, x0: usize, y0: usize, pal: Vec<[i32; 3]>, dither: bool, has_t: bool, s: &mut Scratch) -> Indexed {
    s.gen = s.gen.wrapping_add(1) & 0x00FF_FFFF;
    if s.gen == 0 {
        s.near.fill(0);
        s.gen = 1;
    }
    let gen = s.gen << 8;
    let amp = if dither { dither_amp(&pal) } else { 0.0 };
    let t = pal.len() as u8; // <= 255 when there are transparent pixels
    let mut indices = Vec::with_capacity(w * h);
    for y in 0..h {
        let brow = &BAYER[((y0 + y) & 7) * 8..((y0 + y) & 7) * 8 + 8];
        for x in 0..w {
            let p = &px[(y * w + x) * 4..(y * w + x) * 4 + 4];
            if p[3] == 0 {
                indices.push(t);
                continue;
            }
            let (mut r, mut g, mut b) = (p[2] as i32, p[1] as i32, p[0] as i32);
            if dither {
                let o = ((brow[(x0 + x) & 7] as f32 + 0.5) / 64.0 - 0.5) * amp;
                let o = o.round() as i32;
                r = (r + o).clamp(0, 255);
                g = (g + o).clamp(0, 255);
                b = (b + o).clamp(0, 255);
            }
            let cell = ((r as usize >> 2) << 12) | ((g as usize >> 2) << 6) | (b as usize >> 2);
            let e = s.near[cell];
            let idx = if e & !0xFF == gen {
                e as u8
            } else {
                let i = nearest(&pal, r, g, b);
                s.near[cell] = gen | i as u32;
                i
            };
            indices.push(idx);
        }
    }
    let mut palette: Vec<u8> = pal.iter().flat_map(|c| [c[0] as u8, c[1] as u8, c[2] as u8]).collect();
    let transparent = has_t.then(|| {
        palette.extend_from_slice(&[0, 0, 0]);
        t
    });
    Indexed { palette, transparent, indices, exact: false, dithered: dither }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(q: &Indexed, i: usize) -> [u8; 3] {
        let k = q.indices[i] as usize * 3;
        [q.palette[k], q.palette[k + 1], q.palette[k + 2]]
    }

    #[test]
    fn few_colors_stay_exact() {
        // 3 colors plus transparent pixels.
        let colors = [[10u8, 20, 30, 255], [200, 100, 50, 255], [0, 0, 0, 255], [9, 9, 9, 0]];
        let px: Vec<u8> = (0..64 * 8).flat_map(|i| colors[(i * 7 / 5) % 4]).collect();
        let mut s = Scratch::default();
        let q = quantize(&px, 64, 8, 0, 0, &mut s);
        assert!(q.exact);
        assert_eq!(q.transparent, Some(3), "transparent index right after the 3 colors");
        assert_eq!(q.palette.len(), 4 * 3);
        for (i, p) in px.as_chunks::<4>().0.iter().enumerate() {
            if p[3] == 0 {
                assert_eq!(q.indices[i], 3);
            } else {
                assert_eq!(rgb(&q, i), [p[2], p[1], p[0]]);
            }
        }
    }

    #[test]
    fn exactly_256_colors_without_transparency() {
        let px: Vec<u8> = (0..256u32).flat_map(|i| [i as u8, (i * 3) as u8, 7, 255]).collect();
        let q = quantize(&px, 16, 16, 0, 0, &mut Scratch::default());
        assert!(q.exact);
        assert_eq!(q.transparent, None);
        assert_eq!(q.palette.len(), 256 * 3);
    }

    #[test]
    fn many_colors_are_reduced_closely() {
        // A smooth 2-D gradient: 64 × 64 distinct colors.
        let (w, h) = (256usize, 256usize);
        let px: Vec<u8> = (0..w * h).flat_map(|i| [(i % w) as u8, (i / w) as u8, 128, 255]).collect();
        let q = quantize(&px, w, h, 0, 0, &mut Scratch::default());
        assert!(!q.exact);
        assert!(q.palette.len() <= 256 * 3);
        assert!(q.dithered, "a gradient is smooth content");
        let mut err = 0f64;
        for (i, p) in px.as_chunks::<4>().0.iter().enumerate() {
            let c = rgb(&q, i);
            err += ((c[0] as f64 - p[2] as f64).powi(2) + (c[1] as f64 - p[1] as f64).powi(2) + (c[2] as f64 - p[0] as f64).powi(2)).sqrt();
        }
        let mean = err / (w * h) as f64;
        assert!(mean < 12.0, "mean error {mean:.1}");
    }

    #[test]
    fn flat_ui_with_many_colors_is_not_dithered() {
        // Blocks of 400 distinct flat colors with hard edges.
        let (w, h) = (320usize, 200usize);
        let px: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                let c = (x / 16 + (y / 10) * 20) as u32;
                [(c % 256) as u8, (c / 256 * 100) as u8, (c * 7 % 256) as u8, 255]
            })
            .collect();
        let q = quantize(&px, w, h, 0, 0, &mut Scratch::default());
        assert!(!q.exact);
        assert!(!q.dithered);
    }
}
