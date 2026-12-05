//! Recording export to GIF or MP4.
//!
//! The trimmed range is sampled at the output frame rate: each output frame shows the
//! recording's frame at that time, with the cursor and click highlights drawn in, scaled down
//! with an area filter.
//! Output frames that look the same as the one before are merged into one longer frame, and
//! each frame stores only the box of pixels that changed, with the unchanged pixels inside it
//! transparent. Frames are quantized (`quant.rs`) and LZW-compressed in parallel, then written
//! in order. MP4 uses the same frames at a constant rate: only the changed box is converted to
//! NV12, and every slot goes to the H.264 encoder (`mp4.rs`; unchanged frames cost it little).
//!
//! A `Job` runs on its own threads at low priority (the editor starts one in the background
//! when the export choices settle, so Save and Copy usually find the file already made) and
//! switches to normal priority once the user is waiting for it.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST, THREAD_PRIORITY_NORMAL};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::cursor::{self, Pointer};
use crate::quant;
use crate::recfile::{PixRect, Player, Recording};

/// What to export: the time range (microseconds), frame rate, output size, cursor and click
/// highlights on or off.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Spec {
    pub t0: u64,
    pub t1: u64,
    pub fps: u32,
    pub w: u32,
    pub h: u32,
    pub cursor: bool,
    pub clicks: bool,
    /// MP4 (H.264) instead of GIF.
    pub mp4: bool,
}

impl Spec {
    fn pointer(&self) -> Pointer {
        Pointer { cursor: self.cursor, clicks: self.clicks }
    }
}

pub struct Encoded {
    pub bytes: Vec<u8>,
    /// Frames written; for GIF, how many of them kept their exact colors / were dithered.
    pub frames: usize,
    pub exact: usize,
    pub dithered: usize,
    /// What encoded it ("GIF", or the H.264 encoder Media Foundation picked).
    #[cfg_attr(not(feature = "devtools"), allow(dead_code))]
    pub encoder: String,
}

/// The output time slots of a spec: slot `k` starts at `time(k)`; `time(n)` is the end.
#[derive(Clone, Copy)]
struct Slots {
    t0: u64,
    t1: u64,
    step: f64,
    n: usize,
}

impl Slots {
    fn new(spec: &Spec) -> Slots {
        let t1 = spec.t1.max(spec.t0 + 1);
        let step = 1e6 / spec.fps.max(1) as f64;
        let n = (((t1 - spec.t0) as f64 / step).ceil() as usize).max(1);
        Slots { t0: spec.t0, t1, step, n }
    }

    fn time(&self, k: usize) -> u64 {
        if k >= self.n {
            self.t1
        } else {
            self.t0 + (k as f64 * self.step) as u64
        }
    }
}

pub enum Msg {
    /// Share of the output done, and bytes written so far.
    Progress(f32, u64),
    Done(Result<Encoded, String>),
}

const CANCELLED: &str = "cancelled";
/// More changed rectangles than this are rendered as their bounding box.
const MAX_RECTS: usize = 32;

struct Ctl {
    cancel: AtomicBool,
    urgent: AtomicBool,
}

impl Ctl {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Keeps the calling thread's priority in step: lowest while nobody waits for the result.
    fn pace(&self, cur: &mut Option<bool>) {
        let urgent = self.urgent.load(Ordering::Relaxed);
        if *cur != Some(urgent) {
            *cur = Some(urgent);
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), if urgent { THREAD_PRIORITY_NORMAL } else { THREAD_PRIORITY_LOWEST });
            }
        }
    }
}

/// A running export. Dropping it cancels the work.
pub struct Job {
    pub spec: Spec,
    ctl: Arc<Ctl>,
    rx: Receiver<Msg>,
}

impl Job {
    /// Starts encoding; posts `msg` to `notify` whenever there is news to `poll`.
    pub fn spawn(rec: Arc<Recording>, spec: Spec, urgent: bool, notify: HWND, msg: u32) -> Job {
        let ctl = Arc::new(Ctl { cancel: AtomicBool::new(false), urgent: AtomicBool::new(urgent) });
        let (tx, rx) = mpsc::channel();
        let hwnd = notify.0 as isize;
        let c = ctl.clone();
        std::thread::Builder::new()
            .name("clack-rec-export".into())
            .spawn(move || {
                let post = || unsafe {
                    let _ = PostMessageW(Some(HWND(hwnd as *mut _)), msg, WPARAM(0), LPARAM(0));
                };
                let mut last = (Instant::now(), 0.0f32);
                let mut report = |done: f32, bytes: u64| {
                    if done - last.1 >= 0.01 || last.0.elapsed() >= Duration::from_millis(100) {
                        last = (Instant::now(), done);
                        let _ = tx.send(Msg::Progress(done, bytes));
                        post();
                    }
                };
                let r = if spec.mp4 { encode_mp4(&rec, spec, &c, &mut report) } else { encode_gif(&rec, spec, &c, &mut report) };
                if !c.cancelled() {
                    let _ = tx.send(Msg::Done(r));
                    post();
                }
            })
            .expect("spawn export thread");
        Job { spec, ctl, rx }
    }

    /// Someone is waiting for the result: run at normal priority.
    pub fn set_urgent(&self) {
        self.ctl.urgent.store(true, Ordering::Relaxed);
    }

    pub fn poll(&self) -> Vec<Msg> {
        self.rx.try_iter().collect()
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.ctl.cancel.store(true, Ordering::Relaxed);
    }
}

/// Encodes on the calling thread (harness and tests).
#[cfg(any(test, feature = "devtools"))]
pub fn encode_blocking(rec: &Arc<Recording>, spec: Spec, progress: &mut dyn FnMut(f32, u64)) -> Result<Encoded, String> {
    let ctl = Ctl { cancel: AtomicBool::new(false), urgent: AtomicBool::new(true) };
    if spec.mp4 {
        encode_mp4(rec, spec, &ctl, progress)
    } else {
        encode_gif(rec, spec, &ctl, progress)
    }
}

fn encode_mp4(rec: &Arc<Recording>, spec: Spec, ctl: &Ctl, progress: &mut dyn FnMut(f32, u64)) -> Result<Encoded, String> {
    let (ow, oh) = (spec.w as usize, spec.h as usize);
    if rec.frames.is_empty() {
        return Err("The recording is empty.".into());
    }
    if ow < 2 || oh < 2 || ow % 2 != 0 || oh % 2 != 0 || ow > rec.w || oh > rec.h {
        return Err(format!("Can't make a {ow} × {oh} MP4 from a {} × {} recording.", rec.w, rec.h));
    }
    let slots = Slots::new(&spec);
    let hns = |k: usize| ((slots.time(k) - slots.t0) * 10) as i64;
    let mf = crate::mp4::Mf::start().map_err(|e| format!("Media Foundation isn't available: {}", e.message()))?;
    let mut wr = crate::mp4::Writer::new(spec.w, spec.h, spec.fps).map_err(|e| format!("Couldn't start the H.264 encoder: {}", e.message()))?;
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mut r = Renderer::new(rec.clone(), ow, oh, threads);
    let mut nv12 = vec![0u8; ow * oh * 3 / 2];
    let (mut pace, mut last) = (None, None);
    let pointer = spec.pointer();
    for k in 0..slots.n {
        if ctl.cancelled() {
            return Err(CANCELLED.into());
        }
        ctl.pace(&mut pace);
        let t = slots.time(k);
        let i = rec.frame_at(t);
        let key = (i, cursor::anim_key(rec, t, pointer));
        if last != Some(key) {
            last = Some(key);
            if let Some(b) = r.advance(i, t, pointer).map_err(|e| format!("Couldn't read the recording: {e}"))? {
                r.commit(b);
                crate::mp4::to_nv12(&r.cur, ow, oh, b.x, b.y, b.x + b.w, b.y + b.h, &mut nv12, threads);
            }
        }
        wr.write(&nv12, hns(k), hns(k + 1) - hns(k)).map_err(|e| format!("H.264 encoding failed: {}", e.message()))?;
        progress((k + 1) as f32 / slots.n as f32 * 0.98, 0);
    }
    let encoder = wr.encoder.clone();
    let bytes = wr.finish().map_err(|e| format!("Couldn't finish the MP4: {}", e.message()))?;
    drop(mf);
    Ok(Encoded { bytes, frames: slots.n, exact: 0, dithered: 0, encoder })
}

/// One output frame for the encoders: the changed box, BGRA, alpha 0 where unchanged.
struct FrameJob {
    seq: usize,
    /// Output time slot it starts at.
    k: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    px: Vec<u8>,
}

struct Done {
    seq: usize,
    k: usize,
    frame: gif::Frame<'static>,
    exact: bool,
    dithered: bool,
}

fn encode_gif(rec: &Arc<Recording>, spec: Spec, ctl: &Ctl, progress: &mut dyn FnMut(f32, u64)) -> Result<Encoded, String> {
    let (ow, oh) = (spec.w as usize, spec.h as usize);
    if rec.frames.is_empty() {
        return Err("The recording is empty.".into());
    }
    if ow == 0 || oh == 0 || ow > rec.w || oh > rec.h || ow > u16::MAX as usize || oh > u16::MAX as usize {
        return Err(format!("Can't make a {ow} × {oh} GIF from a {} × {} recording.", rec.w, rec.h));
    }
    let slots = Slots::new(&spec);
    let (t0, n) = (slots.t0, slots.n);
    let time = move |k: usize| slots.time(k);
    // Frame delays in 1/100 s, rounded on the running time so they don't drift. Browsers
    // show delays under 2 as 10, so never go below 2.
    let cs = |k: usize| ((time(k) - t0) as f64 / 10_000.0).round() as i64;
    let delay = |ka: usize, kb: usize| (cs(kb) - cs(ka)).clamp(2, u16::MAX as i64) as u16;

    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let workers = threads.saturating_sub(1).max(1);
    let (job_tx, job_rx) = mpsc::sync_channel::<FrameJob>(workers * 2);
    let job_rx = Mutex::new(job_rx);
    let (res_tx, res_rx) = mpsc::channel::<Done>();

    std::thread::scope(|s| {
        let renderer = s.spawn(move || -> Result<usize, String> {
            let mut pace = None;
            let mut r = Renderer::new(rec.clone(), ow, oh, threads);
            let (mut last, mut seq) = (None, 0usize);
            let pointer = spec.pointer();
            for k in 0..n {
                if ctl.cancelled() {
                    return Err(CANCELLED.into());
                }
                ctl.pace(&mut pace);
                let t = time(k);
                let i = rec.frame_at(t);
                let key = (i, cursor::anim_key(rec, t, pointer));
                if last == Some(key) {
                    continue; // same picture: the frame before lasts longer
                }
                last = Some(key);
                let changed = r.advance(i, t, pointer).map_err(|e| format!("Couldn't read the recording: {e}"))?;
                if let Some(b) = changed {
                    let mut job = r.frame_job(b);
                    job.seq = seq;
                    job.k = k;
                    seq += 1;
                    if job_tx.send(job).is_err() {
                        return Err(CANCELLED.into());
                    }
                }
            }
            Ok(seq)
        });
        for _ in 0..workers {
            let res_tx = res_tx.clone();
            let job_rx = &job_rx;
            s.spawn(move || {
                let mut scratch = quant::Scratch::default();
                let mut pace = None;
                loop {
                    let job = job_rx.lock().map_err(|_| ()).and_then(|rx| rx.recv().map_err(|_| ()));
                    let Ok(job) = job else { break };
                    if ctl.cancelled() {
                        continue; // keep draining so the renderer never blocks
                    }
                    ctl.pace(&mut pace);
                    let q = quant::quantize(&job.px, job.w, job.h, job.x, job.y, &mut scratch);
                    let mut frame = gif::Frame {
                        left: job.x as u16,
                        top: job.y as u16,
                        width: job.w as u16,
                        height: job.h as u16,
                        palette: Some(q.palette),
                        transparent: q.transparent,
                        buffer: Cow::Owned(q.indices),
                        dispose: gif::DisposalMethod::Keep,
                        ..Default::default()
                    };
                    frame.make_lzw_pre_encoded();
                    let _ = res_tx.send(Done { seq: job.seq, k: job.k, frame, exact: q.exact, dithered: q.dithered });
                }
            });
        }
        drop(res_tx);

        // Writer: frames in order; each is written once the next one's start is known.
        let mut pace = None;
        let written = (|| -> Result<Encoded, String> {
            let gif_err = |e: gif::EncodingError| format!("GIF encoding failed: {e}");
            let mut enc = gif::Encoder::new(Vec::new(), ow as u16, oh as u16, &[]).map_err(gif_err)?;
            enc.set_repeat(gif::Repeat::Infinite).map_err(gif_err)?;
            let mut out = Encoded { bytes: Vec::new(), frames: 0, exact: 0, dithered: 0, encoder: "GIF".into() };
            let mut waiting: BTreeMap<usize, Done> = BTreeMap::new();
            let mut next = 0usize;
            let mut held: Option<(usize, gif::Frame<'static>)> = None;
            for d in res_rx.iter() {
                if ctl.cancelled() {
                    return Err(CANCELLED.into());
                }
                ctl.pace(&mut pace);
                waiting.insert(d.seq, d);
                while let Some(d) = waiting.remove(&next) {
                    out.exact += d.exact as usize;
                    out.dithered += d.dithered as usize;
                    if let Some((ka, mut f)) = held.take() {
                        f.delay = delay(ka, d.k);
                        enc.write_lzw_pre_encoded_frame(&f).map_err(gif_err)?;
                        out.frames += 1;
                        progress(d.k as f32 / n as f32, enc.get_ref().len() as u64);
                    }
                    held = Some((d.k, d.frame));
                    next += 1;
                }
            }
            if ctl.cancelled() {
                return Err(CANCELLED.into());
            }
            if let Some((ka, mut f)) = held.take() {
                f.delay = delay(ka, n);
                enc.write_lzw_pre_encoded_frame(&f).map_err(gif_err)?;
                out.frames += 1;
            }
            out.bytes = enc.into_inner().map_err(gif_err)?;
            progress(1.0, out.bytes.len() as u64);
            Ok(out)
        })();
        if written.is_err() {
            ctl.cancel.store(true, Ordering::Relaxed); // stops the renderer; workers drain
        }
        let rendered = renderer.join().unwrap_or_else(|_| Err("The export stopped unexpectedly.".into()));
        match (rendered, written) {
            (Err(e), _) if e != CANCELLED => Err(e),
            (_, Err(e)) => Err(e),
            (Err(e), Ok(_)) => Err(e),
            (Ok(_), Ok(out)) => Ok(out),
        }
    })
}

// ---------------------------------------------------------------------------- rendering

/// Area-filter weights for one axis: output pixel `o` is the weighted sum of source pixels
/// `first[o]..first[o] + taps` (weights sum to 256).
struct Axis {
    first: Vec<usize>,
    taps: usize,
    w: Vec<u16>,
}

fn axis(src: usize, dst: usize) -> Axis {
    let k = src as f64 / dst as f64;
    let taps = k.ceil() as usize + 1;
    let mut first = Vec::with_capacity(dst);
    let mut w = vec![0u16; dst * taps];
    for o in 0..dst {
        let a = o as f64 * k;
        let b = ((o + 1) as f64 * k).min(src as f64);
        let f = (a.floor() as usize).min(src - 1);
        first.push(f);
        let ws = &mut w[o * taps..(o + 1) * taps];
        let (mut sum, mut big) = (0i32, 0usize);
        for (t, wt) in ws.iter_mut().enumerate() {
            let i = f + t;
            if i >= src {
                break;
            }
            let overlap = (b.min((i + 1) as f64) - a.max(i as f64)).max(0.0);
            let v = (overlap / (b - a) * 256.0).round() as i32;
            *wt = v as u16;
            sum += v;
        }
        for t in 0..taps {
            if ws[t] > ws[big] {
                big = t;
            }
        }
        ws[big] = (ws[big] as i32 + 256 - sum) as u16;
    }
    Axis { first, taps, w }
}

/// Scales rows `y0..y0 + out.len() / (ow * 4)`, columns `x0..x0 + w` of the output from `src`.
#[allow(clippy::too_many_arguments)]
fn resample_band(src: &[u8], sw: usize, sh: usize, ax: &Axis, ay: &Axis, out: &mut [u8], ow: usize, x0: usize, w: usize, y0: usize) {
    let hh = out.len() / (ow * 4);
    if hh == 0 || w == 0 {
        return;
    }
    let sy0 = ay.first[y0];
    let sy1 = (ay.first[y0 + hh - 1] + ay.taps).min(sh);
    // Horizontal pass into 8.8 fixed point.
    let mut tmp = vec![0u16; (sy1 - sy0) * w * 3];
    for sy in sy0..sy1 {
        let srow = &src[sy * sw * 4..(sy + 1) * sw * 4];
        let trow = &mut tmp[(sy - sy0) * w * 3..(sy - sy0 + 1) * w * 3];
        for ox in 0..w {
            let o = x0 + ox;
            let f = ax.first[o];
            let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
            for (t, &wt) in ax.w[o * ax.taps..(o + 1) * ax.taps].iter().enumerate() {
                if wt == 0 {
                    continue;
                }
                let p = (f + t) * 4;
                b += srow[p] as u32 * wt as u32;
                g += srow[p + 1] as u32 * wt as u32;
                r += srow[p + 2] as u32 * wt as u32;
            }
            trow[ox * 3] = b as u16;
            trow[ox * 3 + 1] = g as u16;
            trow[ox * 3 + 2] = r as u16;
        }
    }
    // Vertical pass.
    for oy in 0..hh {
        let y = y0 + oy;
        let f = ay.first[y];
        let ws = &ay.w[y * ay.taps..(y + 1) * ay.taps];
        let orow = &mut out[oy * ow * 4..(oy + 1) * ow * 4];
        for ox in 0..w {
            let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
            for (t, &wt) in ws.iter().enumerate() {
                if wt == 0 {
                    continue;
                }
                let i = (f + t - sy0) * w * 3 + ox * 3;
                b += tmp[i] as u32 * wt as u32;
                g += tmp[i + 1] as u32 * wt as u32;
                r += tmp[i + 2] as u32 * wt as u32;
            }
            let d = (x0 + ox) * 4;
            orow[d] = ((b + 32_768) >> 16) as u8;
            orow[d + 1] = ((g + 32_768) >> 16) as u8;
            orow[d + 2] = ((r + 32_768) >> 16) as u8;
            orow[d + 3] = 255;
        }
    }
}

/// Plays the recording and turns frames into output frames (pointer drawn in, scaled,
/// compared with what the GIF shows so far).
struct Renderer {
    rec: Arc<Recording>,
    player: Player<Arc<Recording>>,
    sw: usize,
    sh: usize,
    ow: usize,
    oh: usize,
    scale: Option<(Axis, Axis)>,
    threads: usize,
    /// The output picture now, and what the GIF shows so far.
    cur: Vec<u8>,
    shown: Vec<u8>,
    /// Where the pointer was drawn last (source pixels), and the canvas pixels under it.
    pointer_at: Vec<PixRect>,
    patches: Vec<Vec<u8>>,
    first: bool,
    /// The last `advance` was the first frame (all of it counts as changed).
    full: bool,
}

impl Renderer {
    fn new(rec: Arc<Recording>, ow: usize, oh: usize, threads: usize) -> Renderer {
        let (sw, sh) = (rec.w, rec.h);
        let scale = (ow != sw || oh != sh).then(|| (axis(sw, ow), axis(sh, oh)));
        Renderer {
            player: Player::new(rec.clone()),
            rec,
            sw,
            sh,
            ow,
            oh,
            scale,
            threads,
            cur: vec![0; ow * oh * 4],
            shown: vec![0; ow * oh * 4],
            pointer_at: Vec::new(),
            patches: Vec::new(),
            first: true,
            full: false,
        }
    }

    /// Output pixels that depend on source rectangle `r` (one extra pixel around for safety).
    fn to_out(&self, r: PixRect) -> PixRect {
        if self.scale.is_none() {
            return r;
        }
        let x0 = (r.x * self.ow / self.sw).saturating_sub(1);
        let y0 = (r.y * self.oh / self.sh).saturating_sub(1);
        let x1 = (((r.x + r.w) * self.ow).div_ceil(self.sw) + 1).min(self.ow);
        let y1 = (((r.y + r.h) * self.oh).div_ceil(self.sh) + 1).min(self.oh);
        PixRect::new(x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
    }

    fn draw_out(&mut self, r: PixRect) {
        if r.w == 0 || r.h == 0 {
            return;
        }
        let (sw, ow) = (self.sw, self.ow);
        let src = &self.player.canvas;
        let Some((ax, ay)) = &self.scale else {
            for y in r.y..r.y + r.h {
                let o = (y * sw + r.x) * 4;
                self.cur[o..o + r.w * 4].copy_from_slice(&src[o..o + r.w * 4]);
            }
            return;
        };
        let sh = self.sh;
        let bands = (r.w * r.h / 65_536).clamp(1, self.threads);
        let rows = r.h.div_ceil(bands);
        let region = &mut self.cur[r.y * ow * 4..(r.y + r.h) * ow * 4];
        if bands == 1 {
            resample_band(src, sw, sh, ax, ay, region, ow, r.x, r.w, r.y);
            return;
        }
        std::thread::scope(|s| {
            for (bi, chunk) in region.chunks_mut(rows * ow * 4).enumerate() {
                s.spawn(move || resample_band(src, sw, sh, ax, ay, chunk, ow, r.x, r.w, r.y + bi * rows));
            }
        });
    }

    /// Bounding box of the output pixels that differ from what the GIF shows, within `rects`.
    fn changed_box(&self, rects: &[PixRect]) -> Option<PixRect> {
        let ow = self.ow;
        let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
        for r in rects {
            for y in r.y..r.y + r.h {
                let o = (y * ow + r.x) * 4;
                let (a, b) = (&self.cur[o..o + r.w * 4], &self.shown[o..o + r.w * 4]);
                if a == b {
                    continue;
                }
                let first = (0..r.w).find(|&x| a[x * 4..x * 4 + 4] != b[x * 4..x * 4 + 4]).unwrap_or(0);
                let last = (0..r.w).rev().find(|&x| a[x * 4..x * 4 + 4] != b[x * 4..x * 4 + 4]).unwrap_or(0);
                x0 = x0.min(r.x + first);
                x1 = x1.max(r.x + last + 1);
                y0 = y0.min(y);
                y1 = y1.max(y + 1);
            }
        }
        (x1 > x0).then(|| PixRect::new(x0, y0, x1 - x0, y1 - y0))
    }

    /// Brings the output to recording frame `i` at time `t` and returns the box where it
    /// differs from what was last taken (`frame_job` / `commit`). None when nothing visible
    /// changed.
    fn advance(&mut self, i: usize, t: u64, pointer: Pointer) -> std::io::Result<Option<PixRect>> {
        let (sw, sh) = (self.sw, self.sh);
        let mut dirty = self.player.seek(i)?;
        if self.first {
            dirty = vec![PixRect::new(0, 0, sw, sh)];
        }
        dirty.append(&mut self.pointer_at);
        // Pointer: drawn into the canvas for scaling, the pixels under it put back afterwards
        // (the boxes don't overlap, so each patch holds clean pixels).
        let drawn = cursor::pointer_boxes(&self.rec, i, t, pointer);
        self.patches.resize_with(drawn.len(), Vec::new);
        for (r, patch) in drawn.iter().zip(&mut self.patches) {
            patch.clear();
            for y in r.y..r.y + r.h {
                let o = (y * sw + r.x) * 4;
                patch.extend_from_slice(&self.player.canvas[o..o + r.w * 4]);
            }
        }
        if !drawn.is_empty() {
            cursor::draw_pointer(&self.rec, i, t, pointer, &mut self.player.canvas, sw, sh, 0, 0);
            dirty.extend_from_slice(&drawn);
        }
        if dirty.len() > MAX_RECTS {
            let b = dirty.iter().fold(dirty[0], |a, r| union(a, *r));
            dirty = vec![b];
        }
        let out: Vec<PixRect> = dirty.iter().map(|r| self.to_out(*r)).filter(|r| r.w > 0 && r.h > 0).collect();
        for r in &out {
            self.draw_out(*r);
        }
        for (r, patch) in drawn.iter().zip(&self.patches) {
            for (k, y) in (r.y..r.y + r.h).enumerate() {
                let o = (y * sw + r.x) * 4;
                self.player.canvas[o..o + r.w * 4].copy_from_slice(&patch[k * r.w * 4..(k + 1) * r.w * 4]);
            }
        }
        self.pointer_at = drawn;
        let first = std::mem::take(&mut self.first);
        self.full = first;
        if first {
            return Ok(Some(PixRect::new(0, 0, self.ow, self.oh)));
        }
        Ok(self.changed_box(&out))
    }

    /// The GIF frame for box `b`: changed pixels opaque, the rest transparent; what the GIF
    /// shows follows.
    fn frame_job(&mut self, b: PixRect) -> FrameJob {
        let (ow, first) = (self.ow, self.full);
        let mut px = vec![0u8; b.w * b.h * 4];
        for y in 0..b.h {
            let o = ((b.y + y) * ow + b.x) * 4;
            let cur = &self.cur[o..o + b.w * 4];
            let shown = &mut self.shown[o..o + b.w * 4];
            let dst = &mut px[y * b.w * 4..(y + 1) * b.w * 4];
            for x in 0..b.w {
                let p = x * 4;
                if first || cur[p..p + 4] != shown[p..p + 4] {
                    dst[p..p + 3].copy_from_slice(&cur[p..p + 3]);
                    dst[p + 3] = 255;
                    shown[p..p + 4].copy_from_slice(&cur[p..p + 4]);
                }
            }
        }
        FrameJob { seq: 0, k: 0, x: b.x, y: b.y, w: b.w, h: b.h, px }
    }

    /// Takes box `b` as shown (MP4: every frame is whole).
    fn commit(&mut self, b: PixRect) {
        for y in b.y..b.y + b.h {
            let o = (y * self.ow + b.x) * 4;
            self.shown[o..o + b.w * 4].copy_from_slice(&self.cur[o..o + b.w * 4]);
        }
    }
}

fn union(a: PixRect, b: PixRect) -> PixRect {
    let (x0, y0) = (a.x.min(b.x), a.y.min(b.y));
    let (x1, y1) = ((a.x + a.w).max(b.x + b.w), (a.y + a.h).max(b.y + b.h));
    PixRect::new(x0, y0, x1 - x0, y1 - y0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recfile::{Codec, Cursor, Writer};

    /// A 64×48 recording: a 4-color background, a box moving right one step per frame for
    /// 10 frames at 10 fps, then 1 s with nothing changing.
    fn recording() -> (Arc<Recording>, Vec<Vec<u8>>) {
        recording_sized(64, 48, 1)
    }

    /// The same at `w` × `h`, the box `k` times bigger and faster.
    fn recording_sized(w: usize, h: usize, k: usize) -> (Arc<Recording>, Vec<Vec<u8>>) {
        recording_with(w, h, k, &[])
    }

    /// The same with mouse clicks.
    fn recording_with(w: usize, h: usize, k: usize, clicks: &[crate::recfile::Click]) -> (Arc<Recording>, Vec<Vec<u8>>) {
        let path = std::env::temp_dir().join(format!("clack-test-gif-{}-{:?}.clkr", std::process::id(), std::thread::current().id()));
        let mut wr = Writer::create(&path, w, h, Codec::Auto).unwrap();
        for c in clicks {
            wr.add_click(*c);
        }
        let mut frames = Vec::new();
        let s = k;
        for k in 0..10usize {
            let mut f = vec![0u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    let c: [u8; 4] = if (10 * s..20 * s).contains(&y) && (k * 4 * s..(k * 4 + 8) * s).contains(&x) {
                        [0x40, 0x80, 0xF0, 255]
                    } else if (x / (16 * s) + y / (16 * s)).is_multiple_of(2) {
                        [250, 250, 250, 255]
                    } else {
                        [30, 30, 30, 255]
                    };
                    f[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&c);
                }
            }
            wr.push(k as u64 * 100_000, &f, None, Cursor::default(), false).unwrap();
            frames.push(f);
        }
        (Arc::new(wr.finish(2_000_000).unwrap()), frames)
    }

    /// Decodes a GIF into full RGBA frames with their delays.
    fn decode(bytes: &[u8]) -> (u16, u16, Vec<(u16, Vec<u8>)>) {
        let mut opts = gif::DecodeOptions::new();
        opts.set_color_output(gif::ColorOutput::RGBA);
        let mut d = opts.read_info(bytes).unwrap();
        let (w, h) = (d.width(), d.height());
        let mut canvas = vec![0u8; w as usize * h as usize * 4];
        let mut out = Vec::new();
        while let Some(f) = d.read_next_frame().unwrap() {
            for y in 0..f.height as usize {
                for x in 0..f.width as usize {
                    let s = (y * f.width as usize + x) * 4;
                    if f.buffer[s + 3] == 0 {
                        continue;
                    }
                    let o = ((f.top as usize + y) * w as usize + f.left as usize + x) * 4;
                    canvas[o..o + 4].copy_from_slice(&f.buffer[s..s + 4]);
                }
            }
            out.push((f.delay, canvas.clone()));
        }
        (w, h, out)
    }

    #[test]
    fn gif_round_trip_is_exact_and_timed() {
        let (rec, frames) = recording();
        let spec = Spec { t0: 0, t1: 2_000_000, fps: 20, w: 64, h: 48, cursor: false, clicks: false, mp4: false };
        let out = encode_blocking(&rec, spec, &mut |_, _| {}).unwrap();
        let (w, h, got) = decode(&out.bytes);
        assert_eq!((w, h), (64, 48));
        // 10 distinct pictures; the 20 fps slots between them merge into longer frames.
        assert_eq!(got.len(), 10);
        assert_eq!(out.frames, 10);
        assert_eq!(out.exact, 10, "few colors: exact");
        let total: u32 = got.iter().map(|(d, _)| *d as u32).sum();
        assert_eq!(total, 200, "2 s in 1/100 s");
        assert_eq!(got[0].0, 10);
        assert_eq!(got[9].0, 110, "the last picture stays until the end");
        for (k, (_, px)) in got.iter().enumerate() {
            for (a, b) in px.as_chunks::<4>().0.iter().zip(frames[k].as_chunks::<4>().0) {
                assert_eq!([a[0], a[1], a[2]], [b[2], b[1], b[0]], "frame {k}");
            }
        }
    }

    #[test]
    fn click_highlight_animates_then_leaves_no_trace() {
        // A click in the still second, below the moving box.
        let click = crate::recfile::Click { t_us: 1_200_000, x: 40, y: 34, secondary: false };
        let (rec, frames) = recording_with(64, 48, 1, &[click]);
        let spec = Spec { t0: 0, t1: 2_000_000, fps: 20, w: 64, h: 48, cursor: false, clicks: true, mp4: false };
        let out = encode_blocking(&rec, spec, &mut |_, _| {}).unwrap();
        let (_, _, got) = decode(&out.bytes);
        // 10 pictures, then the ring in each 50 ms slot from 1.20 to 1.65 s, then one frame
        // that takes it away again.
        assert_eq!(got.len(), 10 + 10 + 1);
        assert_eq!(got.iter().map(|(d, _)| *d as u32).sum::<u32>(), 200);
        let at = |px: &[u8], x: usize, y: usize| px[(y * 64 + x) * 4..(y * 64 + x) * 4 + 3].to_vec();
        let ring = at(&got[10].1, 40 + 6, 34);
        assert!(ring[2] > ring[0] + 60, "the ring shows at the press (RGB {ring:?})");
        for (a, b) in got.last().unwrap().1.as_chunks::<4>().0.iter().zip(frames[9].as_chunks::<4>().0) {
            assert_eq!([a[0], a[1], a[2]], [b[2], b[1], b[0]], "no trace of the ring at the end");
        }
        // Off: the click changes nothing.
        let off = encode_blocking(&rec, Spec { clicks: false, ..spec }, &mut |_, _| {}).unwrap();
        assert_eq!(decode(&off.bytes).2.len(), 10);
    }

    #[test]
    fn trimmed_and_scaled() {
        let (rec, _) = recording();
        let spec = Spec { t0: 250_000, t1: 650_000, fps: 10, w: 32, h: 24, cursor: false, clicks: false, mp4: false };
        let out = encode_blocking(&rec, spec, &mut |_, _| {}).unwrap();
        let (w, h, got) = decode(&out.bytes);
        assert_eq!((w, h), (32, 24));
        // Slots at 0.25, 0.35, 0.45, 0.55 s show recording frames 2, 3, 4, 5.
        assert_eq!(got.len(), 4);
        assert_eq!(got.iter().map(|(d, _)| *d as u32).sum::<u32>(), 40);
        // Half size: a 2×2 average. Pixel (0, 0) is light background.
        assert_eq!(&got[0].1[0..3], &[250, 250, 250]);
    }

    #[test]
    fn mp4_round_trip() {
        let (rec, frames) = recording_sized(320, 240, 5);
        let spec = Spec { t0: 0, t1: 2_000_000, fps: 30, w: 320, h: 240, cursor: false, clicks: false, mp4: true };
        let out = encode_blocking(&rec, spec, &mut |_, _| {}).unwrap();
        assert_eq!(out.frames, 60, "constant rate: every slot");
        let _mf = crate::mp4::Mf::start().unwrap();
        let at = |t: &[u8]| out.bytes.windows(4).position(|w| w == t).unwrap();
        assert!(at(b"moov") < at(b"mdat"), "index in front");
        let got = crate::mp4::decode(&out.bytes, 320, 240).unwrap();
        assert_eq!(got.len(), 60, "decoded frames ({})", out.encoder);
        // Windows' software H.264 encoder writes a constant ctts offset (usually one frame)
        // for B-frame reordering so PTS >= DTS; hardware encoders typically start at 0.
        let t0 = got[0].0;
        assert!((0..=666_667).contains(&t0), "unexpected initial timestamp {t0} ({})", out.encoder);
        // Slot k shows recording frame min(k / 3, 9).
        for (k, (t, px)) in got.iter().enumerate() {
            assert!(((*t - t0) - k as i64 * 333_333).abs() < 20_000, "slot {k} at {t} (t0={t0}, {})", out.encoder);
            let src = &frames[(k / 3).min(9)];
            let err: u64 = px.as_chunks::<4>().0.iter().zip(src.as_chunks::<4>().0).map(|(a, b)| (0..3).map(|c| a[c].abs_diff(b[c]) as u64).sum::<u64>()).sum();
            let mean = err as f64 / (320.0 * 240.0 * 3.0);
            assert!(mean < 3.0, "slot {k}: mean error {mean:.2} ({})", out.encoder);
        }
    }

    #[test]
    fn area_weights_sum_to_one() {
        for (src, dst) in [(100, 50), (1920, 1280), (2880, 1440), (7, 3), (5, 5)] {
            let a = axis(src, dst);
            for o in 0..dst {
                let s: u32 = a.w[o * a.taps..(o + 1) * a.taps].iter().map(|w| *w as u32).sum();
                assert_eq!(s, 256, "{src}->{dst} at {o}");
                assert!(a.first[o] < src);
            }
        }
    }
}
