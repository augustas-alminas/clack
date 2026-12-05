//! Screen recorder: Desktop Duplication of one region of one monitor into a `recfile` stream.
//!
//! Runs on its own thread with its own D3D11 device on the GPU that drives the monitor, so it
//! never contends with the UI thread's device. Desktop Duplication delivers a frame only when
//! the screen changes. The recorder paces itself to `max_fps` by not asking for a frame sooner
//! (changes accumulate meanwhile), copies only the dirty rectangles inside the region into a
//! region-sized staging texture, reads them into a CPU copy of the region (rotated into
//! desktop orientation on rotated monitors) and hands that to the stream writer, which diffs
//! tiles and compresses what changed. The cursor comes separately from the duplication and is
//! stored as its own track. Mouse clicks are not in the duplication at all: a small thread
//! listens to raw mouse input (no input hook) and the recorder keeps the presses inside the
//! region.
//!
//! Lifecycle: `arm` (creates the device, waits) → `start` → `pause`/`resume` → `stop` (returns
//! the recording) or drop (cancels and deletes it).

use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{w, Interface};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, GetWindowThreadProcessId, PostThreadMessageW, RegisterClassW, WindowFromPoint,
    HWND_MESSAGE, MSG, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_DOWN, SM_SWAPBUTTON, WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT, WM_QUIT, WNDCLASSW,
};

use crate::recfile::{Click, Codec, Cursor, CursorShape, PixRect, Recording, Writer};

const ARMED: u8 = 0;
const RUNNING: u8 = 1;
const PAUSED: u8 = 2;
const STOP: u8 = 3;
const CANCEL: u8 = 4;
/// More dirty rectangles than this in one frame are replaced by their bounding box.
const MAX_BOXES: usize = 48;
/// Boxes with more pixel bytes than this are copied on several threads.
const PAR_BLIT_BYTES: usize = 1 << 20;

pub struct Spec {
    /// Region to record, screen coordinates. Clamped to the monitor the recorder was armed on.
    pub region: RECT,
    pub max_fps: u32,
    pub codec: Codec,
    /// DPI scale of the monitor (stored with the recording: it sizes the click highlights).
    pub scale: f32,
    /// Harness: also read the whole region every frame and compare (slow).
    pub verify: bool,
}

/// A button press as the click watcher saw it: QPC time and screen position.
#[derive(Clone, Copy, Debug)]
struct RawClick {
    qpc: i64,
    x: i32,
    y: i32,
    secondary: bool,
}

/// Collects mouse button presses while the recording runs, through raw input on its own
/// thread (a message-only window registered as an input sink: no hook in the input path, and
/// no press is too short to see). Stops when dropped.
struct ClickWatch {
    seen: Arc<Mutex<Vec<RawClick>>>,
    /// The watcher thread and its id (for WM_QUIT), when it is listening.
    thread: Option<(u32, JoinHandle<()>)>,
}

impl ClickWatch {
    fn start() -> ClickWatch {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let v = seen.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::Builder::new().name("clack clicks".into()).spawn(move || watch_clicks(&v, &tx)).ok();
        // The thread says when it listens (its id), or that it couldn't (and then ends).
        let thread = handle.and_then(|h| match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Some(id)) => Some((id, h)),
            Ok(None) => {
                let _ = h.join();
                None
            }
            Err(_) => None,
        });
        ClickWatch { seen, thread }
    }

    fn take(&self) -> Vec<RawClick> {
        self.seen.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default()
    }
}

impl Drop for ClickWatch {
    fn drop(&mut self) {
        if let Some((id, h)) = self.thread.take() {
            unsafe {
                let _ = PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            let _ = h.join();
        }
    }
}

fn watch_clicks(seen: &Mutex<Vec<RawClick>>, ready: &std::sync::mpsc::Sender<Option<u32>>) {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).map(Into::into).unwrap_or_default();
        let class = w!("clack.clicks");
        let wc = WNDCLASSW { lpfnWndProc: Some(clicks_proc), hInstance: hinst, lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc); // fails harmlessly when a previous recording registered it
        let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), class, None, WINDOW_STYLE(0), 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(hinst), None) else {
            let _ = ready.send(None);
            return;
        };
        let size = std::mem::size_of::<RAWINPUTDEVICE>() as u32;
        // Generic desktop page, mouse usage.
        let mouse = RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x02, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd };
        if RegisterRawInputDevices(&[mouse], size).is_err() {
            let _ = DestroyWindow(hwnd);
            let _ = ready.send(None);
            return;
        }
        let _ = ready.send(Some(GetCurrentThreadId()));
        // Raw input reports the physical buttons; with swapped buttons the right one is the
        // primary.
        let swapped = GetSystemMetrics(SM_SWAPBUTTON) != 0;
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if msg.message == WM_INPUT {
                let (left, right) = buttons_down(HRAWINPUT(msg.lParam.0 as *mut _));
                for (down, physical_right) in [(left, false), (right, true)] {
                    let mut p = POINT::default();
                    if down && GetCursorPos(&mut p).is_ok() && !own_window_at(p) {
                        if let Ok(mut v) = seen.lock() {
                            v.push(RawClick { qpc: qpc_now(), x: p.x, y: p.y, secondary: physical_right != swapped });
                        }
                    }
                }
            }
            DispatchMessageW(&msg);
        }
        let remove = RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x02, dwFlags: RIDEV_REMOVE, hwndTarget: HWND::default() };
        let _ = RegisterRawInputDevices(&[remove], size);
        let _ = DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn clicks_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// Which buttons (physical left, right) went down in a raw input message.
fn buttons_down(h: HRAWINPUT) -> (bool, bool) {
    let mut ri = RAWINPUT::default();
    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
    let got = unsafe { GetRawInputData(h, RID_INPUT, Some(&mut ri as *mut RAWINPUT as *mut _), &mut size, std::mem::size_of::<RAWINPUTHEADER>() as u32) };
    if got == u32::MAX || got == 0 || ri.header.dwType != RIM_TYPEMOUSE.0 {
        return (false, false);
    }
    let flags = unsafe { ri.data.mouse.Anonymous.Anonymous.usButtonFlags } as u32;
    (flags & RI_MOUSE_LEFT_BUTTON_DOWN != 0, flags & RI_MOUSE_RIGHT_BUTTON_DOWN != 0)
}

/// Where and when a press lands in the recording: region pixels and recording time. None
/// when it is outside the region (whose top-left is `origin` on the screen and size `size`)
/// or before `floor` (during a pause); `paused` is the paused time so far, in QPC ticks.
fn place_click(c: &RawClick, origin: (i32, i32), size: (usize, usize), t0: i64, freq: i64, (paused, floor): (i64, i64)) -> Option<Click> {
    let (x, y) = (c.x - origin.0, c.y - origin.1);
    let inside = x >= 0 && y >= 0 && (x as usize) < size.0 && (y as usize) < size.1;
    (inside && c.qpc >= floor).then(|| Click { t_us: qpc_us(c.qpc - t0 - paused, freq), x, y, secondary: c.secondary })
}

/// Whether one of Clack's windows is at `p` (the record bar: its clicks are not part of the
/// recording).
fn own_window_at(p: POINT) -> bool {
    unsafe {
        let hwnd = WindowFromPoint(p);
        if hwnd.is_invalid() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        pid == GetCurrentProcessId()
    }
}

/// What the record bar shows.
#[derive(Clone, Copy, Debug, Default)]
pub struct Live {
    pub frames: u64,
    pub bytes: u64,
    /// Recorded time, pauses excluded.
    pub elapsed_ms: u64,
    pub paused: bool,
}

/// Per written frame that carried pixels (harness).
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameTiming {
    /// Copy on the GPU and wait for it (Map).
    pub gpu_us: u32,
    /// Copy (and rotate) into the CPU image.
    pub read_us: u32,
    pub diff_us: u32,
    pub encode_us: u32,
    pub write_us: u32,
    pub bytes: u32,
    pub boxes: u16,
    pub key: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub adapter: String,
    pub rotation: u32,
    pub region: (usize, usize),
    pub device_ms: f64,
    pub dup_ms: f64,
    pub first_frame_ms: f64,
    pub acquired: u64,
    pub image_frames: u64,
    pub pointer_only: u64,
    /// Image frames whose changes were all outside the region (or identical).
    pub unchanged: u64,
    pub written: u64,
    pub keys: u64,
    /// Frames that had an image but no dirty-rectangle metadata (whole region copied).
    pub no_metadata: u64,
    pub access_lost: u64,
    pub verify_frames: u64,
    pub verify_mismatches: u64,
    pub timings: Vec<FrameTiming>,
    pub cursor_check: Option<String>,
}

pub struct Outcome {
    pub rec: Recording,
    pub stats: Stats,
    /// The region at the end (harness: compared with a replay).
    pub last: Vec<u8>,
    /// Why the recording ended early, if it did (display change, capture error).
    pub warning: Option<String>,
}

struct Ctl {
    state: AtomicU8,
    live: Mutex<Live>,
    /// Set by `start`.
    spec: Mutex<Option<Spec>>,
}

pub struct Recorder {
    ctl: Arc<Ctl>,
    handle: Option<JoinHandle<Result<Outcome, String>>>,
}

impl Recorder {
    /// Prepares a recording on the monitor under the center of `at` (screen coordinates): a
    /// new thread creates its device there (100–300 ms on a discrete GPU) and waits for
    /// `start`. Nothing is captured before that.
    pub fn arm(at: RECT) -> Recorder {
        let ctl = Arc::new(Ctl { state: AtomicU8::new(ARMED), live: Mutex::new(Live::default()), spec: Mutex::new(None) });
        let c = ctl.clone();
        let handle = std::thread::Builder::new()
            .name("clack recorder".into())
            .spawn(move || run(at, &c))
            .expect("spawn recorder thread");
        Recorder { ctl, handle: Some(handle) }
    }

    fn transition(&self, from: u8, to: u8) {
        if self.ctl.state.compare_exchange(from, to, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            if let Some(h) = &self.handle {
                h.thread().unpark();
            }
        }
    }

    /// Starts recording `spec.region` (it must lie on the armed monitor; it is clipped to it).
    pub fn start(&self, spec: Spec) {
        *self.ctl.spec.lock().unwrap() = Some(spec);
        self.transition(ARMED, RUNNING);
    }

    #[allow(dead_code)]
    pub fn pause(&self) {
        self.transition(RUNNING, PAUSED);
    }

    #[allow(dead_code)]
    pub fn resume(&self) {
        self.transition(PAUSED, RUNNING);
    }

    #[allow(dead_code)]
    pub fn live(&self) -> Live {
        *self.ctl.live.lock().unwrap()
    }

    /// True once the thread has ended by itself (error, display change).
    #[allow(dead_code)]
    pub fn finished(&self) -> bool {
        self.handle.as_ref().is_none_or(|h| h.is_finished())
    }

    /// Ends the recording and returns it.
    pub fn stop(mut self) -> Result<Outcome, String> {
        self.ctl.state.store(STOP, Ordering::SeqCst);
        let h = self.handle.take().expect("recorder thread");
        h.thread().unpark();
        h.join().unwrap_or_else(|_| Err("recorder thread panicked".into()))
    }
}

impl Drop for Recorder {
    /// Dropping without `stop` cancels: the thread ends and the stream file is deleted.
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            self.ctl.state.store(CANCEL, Ordering::SeqCst);
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

/// A monitor as Desktop Duplication sees it (harness listing).
pub struct OutputInfo {
    pub rect: RECT,
    pub rotation: u32,
    pub adapter: String,
}

pub fn outputs() -> Vec<OutputInfo> {
    let mut v = Vec::new();
    for_each_output(|_, _, adapter, desc| {
        v.push(OutputInfo { rect: desc.DesktopCoordinates, rotation: desc.Rotation.0 as u32, adapter: adapter.to_string() });
        false
    });
    v
}

struct Output {
    adapter: IDXGIAdapter1,
    output: IDXGIOutput1,
    adapter_name: String,
    desk: RECT,
    rot: DXGI_MODE_ROTATION,
}

/// Calls `f` for every output attached to the desktop until it returns true.
fn for_each_output(mut f: impl FnMut(&IDXGIAdapter1, &IDXGIOutput, &str, &DXGI_OUTPUT_DESC) -> bool) {
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return };
        let mut ai = 0;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            ai += 1;
            let name = adapter.GetDesc1().map(|d| crate::util::from_wide(&d.Description)).unwrap_or_default();
            let mut oi = 0;
            while let Ok(output) = adapter.EnumOutputs(oi) {
                oi += 1;
                let Ok(desc) = output.GetDesc() else { continue };
                if desc.AttachedToDesktop.as_bool() && f(&adapter, &output, &name, &desc) {
                    return;
                }
            }
        }
    }
}

fn find_output(region: &RECT) -> Option<Output> {
    let (cx, cy) = ((region.left + region.right) / 2, (region.top + region.bottom) / 2);
    let mut found = None;
    for_each_output(|adapter, output, name, desc| {
        let d = desc.DesktopCoordinates;
        if cx >= d.left && cx < d.right && cy >= d.top && cy < d.bottom {
            if let Ok(o1) = output.cast::<IDXGIOutput1>() {
                found = Some(Output { adapter: adapter.clone(), output: o1, adapter_name: name.to_string(), desk: d, rot: desc.Rotation });
                return true;
            }
        }
        false
    });
    found
}

/// A rectangle in staging coordinates (the region's box in the duplicated texture).
#[derive(Clone, Copy, Debug)]
struct TBox {
    l: u32,
    t: u32,
    r: u32,
    b: u32,
}

/// Where the region lies in the monitor and in the (unrotated) duplicated texture.
struct Geometry {
    rot: DXGI_MODE_ROTATION,
    /// Region in monitor-local desktop coordinates.
    x0: i32,
    y0: i32,
    rw: usize,
    rh: usize,
    /// Region box in texture coordinates.
    bl: u32,
    bt: u32,
    bw: u32,
    bh: u32,
    /// Expected texture size.
    tw: u32,
    th: u32,
}

impl Geometry {
    /// `desk`: the monitor in screen coordinates (desktop orientation); `region` likewise.
    fn new(desk: RECT, rot: DXGI_MODE_ROTATION, region: &RECT) -> Option<Geometry> {
        let d = desk;
        let (dw, dh) = (d.right - d.left, d.bottom - d.top);
        let x0 = region.left.max(d.left) - d.left;
        let y0 = region.top.max(d.top) - d.top;
        let x1 = region.right.min(d.right) - d.left;
        let y1 = region.bottom.min(d.bottom) - d.top;
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        // Inverse of the texture → desktop mapping in `capture::rotate_copy`.
        let (l, t, r, b) = match rot {
            DXGI_MODE_ROTATION_ROTATE90 => (y0, dw - x1, y1, dw - x0),
            DXGI_MODE_ROTATION_ROTATE180 => (dw - x1, dh - y1, dw - x0, dh - y0),
            DXGI_MODE_ROTATION_ROTATE270 => (dh - y1, x0, dh - y0, x1),
            _ => (x0, y0, x1, y1),
        };
        let (tw, th) = if matches!(rot, DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270) { (dh, dw) } else { (dw, dh) };
        Some(Geometry {
            rot,
            x0,
            y0,
            rw: (x1 - x0) as usize,
            rh: (y1 - y0) as usize,
            bl: l as u32,
            bt: t as u32,
            bw: (r - l) as u32,
            bh: (b - t) as u32,
            tw: tw as u32,
            th: th as u32,
        })
    }

    fn full(&self) -> TBox {
        TBox { l: 0, t: 0, r: self.bw, b: self.bh }
    }

    fn src_box(&self, b: &TBox) -> D3D11_BOX {
        D3D11_BOX { left: self.bl + b.l, top: self.bt + b.t, front: 0, right: self.bl + b.r, bottom: self.bt + b.b, back: 1 }
    }

    /// Texture rectangle → part inside the region, in staging coordinates.
    fn clip(&self, r: &RECT) -> Option<TBox> {
        let (bl, bt) = (self.bl as i32, self.bt as i32);
        let l = r.left.max(bl);
        let t = r.top.max(bt);
        let rr = r.right.min(bl + self.bw as i32);
        let b = r.bottom.min(bt + self.bh as i32);
        (rr > l && b > t).then(|| TBox { l: (l - bl) as u32, t: (t - bt) as u32, r: (rr - bl) as u32, b: (b - bt) as u32 })
    }

    /// Staging rectangle → region rectangle in desktop orientation (see `blit`).
    fn to_region(&self, b: &TBox) -> PixRect {
        let (l, t, r, bb) = (b.l as usize, b.t as usize, b.r as usize, b.b as usize);
        match self.rot {
            DXGI_MODE_ROTATION_ROTATE90 => PixRect::new(self.rw - bb, l, bb - t, r - l),
            DXGI_MODE_ROTATION_ROTATE270 => PixRect::new(t, self.rh - r, bb - t, r - l),
            DXGI_MODE_ROTATION_ROTATE180 => PixRect::new(self.rw - r, self.rh - bb, r - l, bb - t),
            _ => PixRect::new(l, t, r - l, bb - t),
        }
    }
}

/// Copies staging box `b` into the region image `dst` (desktop orientation), rotating as
/// needed and forcing alpha to opaque. Large boxes are split across threads in bands of
/// destination rows.
fn blit(src: &[u8], pitch: usize, b: &TBox, geo: &Geometry, dst: &mut [u8], threads: usize) {
    let r = geo.to_region(b);
    let row = geo.rw * 4;
    let threads = if r.w * r.h * 4 >= PAR_BLIT_BYTES { threads.min(r.h) } else { 1 };
    let rows = &mut dst[r.y * row..(r.y + r.h) * row];
    let job = |uy0: usize, part: &mut [u8]| match geo.rot {
        DXGI_MODE_ROTATION_ROTATE90 => blit_rotated(src, pitch, geo, r, uy0, part, |ux, uy| (uy, geo.rw - 1 - ux)),
        DXGI_MODE_ROTATION_ROTATE270 => blit_rotated(src, pitch, geo, r, uy0, part, |ux, uy| (geo.rh - 1 - uy, ux)),
        DXGI_MODE_ROTATION_ROTATE180 => blit_rotated(src, pitch, geo, r, uy0, part, |ux, uy| (geo.rw - 1 - ux, geo.rh - 1 - uy)),
        _ => {
            // Staging coordinates equal region coordinates.
            for (j, d) in part.chunks_exact_mut(row).enumerate() {
                let s = (uy0 + j) * pitch + r.x * 4;
                copy_opaque(&mut d[r.x * 4..(r.x + r.w) * 4], &src[s..s + r.w * 4]);
            }
        }
    };
    if threads <= 1 {
        job(r.y, rows);
        return;
    }
    let band = r.h.div_ceil(threads);
    std::thread::scope(|s| {
        for (i, part) in rows.chunks_mut(band * row).enumerate() {
            let job = &job;
            s.spawn(move || job(r.y + i * band, part));
        }
    });
}

/// Rotated case of `blit`: walks the destination in 64×64 blocks (the matching staging block
/// stays in cache) and reads staging pixel `inv(ux, uy)` for each region pixel.
fn blit_rotated(src: &[u8], pitch: usize, geo: &Geometry, r: PixRect, uy0: usize, part: &mut [u8], inv: impl Fn(usize, usize) -> (usize, usize)) {
    const B: usize = 64;
    let row = geo.rw * 4;
    let n = part.len() / row;
    for jb in (0..n).step_by(B) {
        for xb in (r.x..r.x + r.w).step_by(B) {
            for j in jb..(jb + B).min(n) {
                let d = &mut part[j * row..(j + 1) * row];
                for ux in xb..(xb + B).min(r.x + r.w) {
                    let (lx, ly) = inv(ux, uy0 + j);
                    let s = ly * pitch + lx * 4;
                    let v = u32::from_le_bytes([src[s], src[s + 1], src[s + 2], src[s + 3]]) | 0xFF00_0000;
                    d[ux * 4..ux * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
            }
        }
    }
}

fn copy_opaque(d: &mut [u8], s: &[u8]) {
    for (d, s) in d.as_chunks_mut::<4>().0.iter_mut().zip(s.as_chunks::<4>().0) {
        let v = u32::from_le_bytes(*s) | 0xFF00_0000;
        *d = v.to_le_bytes();
    }
}

fn create_device(adapter: &IDXGIAdapter1) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut dev, mut ctx) = (None, None);
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )?;
    }
    Ok((dev.unwrap(), ctx.unwrap()))
}

fn staging(dev: &ID3D11Device, w: u32, h: u32) -> windows::core::Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut t = None;
    unsafe { dev.CreateTexture2D(&desc, None, Some(&mut t))? };
    Ok(t.unwrap())
}

/// Maps a staging texture and copies `boxes` into `dst`.
fn read_boxes(ctx: &ID3D11DeviceContext, tex: &ID3D11Texture2D, boxes: &[TBox], geo: &Geometry, dst: &mut [u8], threads: usize) -> windows::core::Result<()> {
    unsafe {
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(tex, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
        let pitch = m.RowPitch as usize;
        let src = std::slice::from_raw_parts(m.pData as *const u8, pitch * geo.bh as usize);
        for b in boxes {
            blit(src, pitch, b, geo, dst, threads);
        }
        ctx.Unmap(tex, 0);
    }
    Ok(())
}

/// Dirty and moved rectangles of the acquired frame, clipped to the region. Returns false
/// when the frame carries no metadata (the caller copies the whole region).
fn dirty_boxes(d: &IDXGIOutputDuplication, info: &DXGI_OUTDUPL_FRAME_INFO, geo: &Geometry, moves: &mut Vec<DXGI_OUTDUPL_MOVE_RECT>, rects: &mut Vec<RECT>, out: &mut Vec<TBox>) -> bool {
    let size = info.TotalMetadataBufferSize as usize;
    if size == 0 {
        return false;
    }
    unsafe {
        moves.resize(size / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>() + 1, Default::default());
        let mut need = 0u32;
        let bytes = (moves.len() * std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32;
        if d.GetFrameMoveRects(bytes, moves.as_mut_ptr(), &mut need).is_err() {
            return false;
        }
        let n = need as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
        out.extend(moves[..n].iter().filter_map(|m| geo.clip(&m.DestinationRect)));
        rects.resize(size / std::mem::size_of::<RECT>() + 1, Default::default());
        let bytes = (rects.len() * std::mem::size_of::<RECT>()) as u32;
        if d.GetFrameDirtyRects(bytes, rects.as_mut_ptr(), &mut need).is_err() {
            return false;
        }
        let n = need as usize / std::mem::size_of::<RECT>();
        out.extend(rects[..n].iter().filter_map(|r| geo.clip(r)));
    }
    if out.len() > MAX_BOXES {
        let u = out.iter().fold(out[0], |a, b| TBox { l: a.l.min(b.l), t: a.t.min(b.t), r: a.r.max(b.r), b: a.b.max(b.b) });
        out.clear();
        out.push(u);
    }
    true
}

fn qpc_now() -> i64 {
    let mut v = 0;
    unsafe {
        let _ = QueryPerformanceCounter(&mut v);
    }
    v
}

fn qpc_us(ticks: i64, freq: i64) -> u64 {
    (ticks.max(0) as i128 * 1_000_000 / freq.max(1) as i128) as u64
}

fn temp_path() -> std::path::PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("clack-rec-{}-{n}.clkr", std::process::id()))
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn run(at: RECT, ctl: &Ctl) -> Result<Outcome, String> {
    let mut stats = Stats::default();
    let t = Instant::now();
    let out = find_output(&at).ok_or("no monitor there")?;
    let (dev, ctx) = create_device(&out.adapter).map_err(|e| format!("D3D11 device: {e}"))?;
    stats.device_ms = ms(t);
    stats.adapter = out.adapter_name.clone();
    stats.rotation = out.rot.0 as u32;

    while ctl.state.load(Ordering::SeqCst) == ARMED {
        std::thread::park_timeout(Duration::from_millis(100));
    }
    if ctl.state.load(Ordering::SeqCst) == CANCEL {
        return Err("cancelled".into());
    }
    let spec = ctl.spec.lock().unwrap().take().ok_or("no recording area")?;
    let geo = Geometry::new(out.desk, out.rot, &spec.region).ok_or("the recording area is not on this monitor")?;
    stats.region = (geo.rw, geo.rh);
    let stage = staging(&dev, geo.bw, geo.bh).map_err(|e| format!("staging texture: {e}"))?;
    let check = if spec.verify { Some(staging(&dev, geo.bw, geo.bh).map_err(|e| e.to_string())?) } else { None };

    let mut freq = 0;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    let t0 = qpc_now();
    let started = Instant::now();
    let mut dup = Some(unsafe { out.output.DuplicateOutput(&dev) }.map_err(|e| format!("Desktop Duplication: {e}"))?);
    stats.dup_ms = ms(started);

    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 16);
    let mut writer = Writer::create(&temp_path(), geo.rw, geo.rh, spec.codec).map_err(|e| format!("recording file: {e}"))?;
    let mut cur = vec![0u8; geo.rw * geo.rh * 4];
    let mut scratch = if spec.verify { vec![0u8; cur.len()] } else { Vec::new() };
    let (mut moves, mut rects, mut boxes, mut shape_buf) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut need_full = true;
    let mut have_image = false;
    let mut cursor = Cursor::default();
    let interval = Duration::from_secs_f64(1.0 / spec.max_fps.clamp(1, 240) as f64);
    let mut next_due = Instant::now();
    let (mut paused_qpc, mut floor_qpc) = (0i64, t0);
    let mut pause_start: Option<i64> = None;
    let mut warning = None;
    let mut last_retry = Instant::now();
    let clicks = ClickWatch::start();
    // Presses inside the region, on the recording's clock; those during a pause are dropped.
    let origin = (out.desk.left + geo.x0, out.desk.top + geo.y0);
    let keep_clicks = |writer: &mut Writer, raw: Vec<RawClick>, paused_qpc: i64, floor_qpc: i64| {
        for c in &raw {
            if let Some(c) = place_click(c, origin, (geo.rw, geo.rh), t0, freq, (paused_qpc, floor_qpc)) {
                writer.add_click(c);
            }
        }
    };

    loop {
        match ctl.state.load(Ordering::SeqCst) {
            STOP | CANCEL => break,
            PAUSED => {
                if pause_start.is_none() {
                    pause_start = Some(qpc_now());
                    ctl.live.lock().unwrap().paused = true;
                }
                std::thread::park_timeout(Duration::from_millis(50));
                continue;
            }
            _ => {
                if let Some(p) = pause_start.take() {
                    let now = qpc_now();
                    paused_qpc += now - p;
                    floor_qpc = now;
                    ctl.live.lock().unwrap().paused = false;
                }
            }
        }
        ctl.live.lock().unwrap().elapsed_ms = qpc_us(qpc_now() - t0 - paused_qpc, freq) / 1000;
        keep_clicks(&mut writer, clicks.take(), paused_qpc, floor_qpc);
        let now = Instant::now();
        if now < next_due {
            std::thread::sleep((next_due - now).min(Duration::from_millis(20)));
            continue;
        }
        let Some(d) = dup.as_ref() else {
            // Access lost (secure desktop, mode change, full-screen app): retry.
            if last_retry.elapsed() >= Duration::from_millis(100) {
                last_retry = Instant::now();
                match reopen(&out, &dev) {
                    Ok(Some(nd)) => {
                        dup = Some(nd);
                        need_full = true;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warning = Some(e);
                        break;
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(20));
            }
            continue;
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        match unsafe { d.AcquireNextFrame(20, &mut info, &mut res) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                dup = None;
                stats.access_lost += 1;
                continue;
            }
            Err(e) => {
                warning = Some(format!("capture stopped: {e}"));
                break;
            }
        }
        let t_frame = Instant::now();
        next_due = if t_frame > next_due + interval { t_frame + interval } else { next_due + interval };
        stats.acquired += 1;

        // Cursor.
        let mut new_shape = None;
        if info.LastMouseUpdateTime != 0 {
            cursor.visible = info.PointerPosition.Visible.as_bool();
            cursor.x = info.PointerPosition.Position.x - geo.x0;
            cursor.y = info.PointerPosition.Position.y - geo.y0;
        }
        if info.PointerShapeBufferSize > 0 {
            shape_buf.resize(info.PointerShapeBufferSize as usize, 0u8);
            let mut need = 0u32;
            let mut si = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            if unsafe { d.GetFramePointerShape(shape_buf.len() as u32, shape_buf.as_mut_ptr().cast(), &mut need, &mut si) }.is_ok() {
                let len = ((si.Pitch * si.Height) as usize).min(need as usize).min(shape_buf.len());
                new_shape = Some(CursorShape { kind: si.Type, w: si.Width, h: si.Height, pitch: si.Pitch, hot_x: si.HotSpot.x, hot_y: si.HotSpot.y, data: shape_buf[..len].to_vec() });
            }
        }

        // Pixels: queue copies of what changed inside the region, then release the frame.
        let image = info.LastPresentTime != 0;
        boxes.clear();
        let mut gpu_err = None;
        if image {
            stats.image_frames += 1;
            match res.as_ref().map(|r| r.cast::<ID3D11Texture2D>()) {
                Some(Ok(tex)) => {
                    if need_full {
                        let mut desc = D3D11_TEXTURE2D_DESC::default();
                        unsafe { tex.GetDesc(&mut desc) };
                        if desc.Width != geo.tw || desc.Height != geo.th || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                            gpu_err = Some(format!("unexpected desktop image {}x{} format {}", desc.Width, desc.Height, desc.Format.0));
                        } else {
                            boxes.push(geo.full());
                        }
                    } else if !dirty_boxes(d, &info, &geo, &mut moves, &mut rects, &mut boxes) {
                        stats.no_metadata += 1;
                        boxes.clear();
                        boxes.push(geo.full());
                    }
                    unsafe {
                        for b in &boxes {
                            ctx.CopySubresourceRegion(&stage, 0, b.l, b.t, 0, &tex, 0, Some(&geo.src_box(b)));
                        }
                        if let (Some(c), false) = (&check, boxes.is_empty()) {
                            ctx.CopySubresourceRegion(c, 0, 0, 0, 0, &tex, 0, Some(&geo.src_box(&geo.full())));
                        }
                    }
                }
                _ => gpu_err = Some("frame without a desktop texture".into()),
            }
        }
        unsafe {
            let _ = d.ReleaseFrame();
        }
        if let Some(e) = gpu_err {
            warning = Some(e);
            break;
        }

        let mut timing = FrameTiming { boxes: boxes.len() as u16, ..Default::default() };
        let was_full = need_full && !boxes.is_empty();
        if !boxes.is_empty() {
            let t = Instant::now();
            // Map waits for the copies; the blit runs inside read_boxes, so split the time
            // with a zero-box map first.
            if let Err(e) = read_boxes(&ctx, &stage, &[], &geo, &mut cur, threads) {
                warning = Some(format!("read back: {e}"));
                break;
            }
            timing.gpu_us = t.elapsed().as_micros() as u32;
            let t = Instant::now();
            if let Err(e) = read_boxes(&ctx, &stage, &boxes, &geo, &mut cur, threads) {
                warning = Some(format!("read back: {e}"));
                break;
            }
            timing.read_us = t.elapsed().as_micros() as u32;
            if let Some(c) = &check {
                if read_boxes(&ctx, c, &[geo.full()], &geo, &mut scratch, threads).is_ok() {
                    stats.verify_frames += 1;
                    if scratch != cur {
                        stats.verify_mismatches += 1;
                    }
                }
            }
            if !have_image {
                stats.first_frame_ms = ms(started);
            }
            have_image = true;
            need_full = false;
        }
        if let Some(s) = new_shape {
            if stats.cursor_check.is_none() && info.LastMouseUpdateTime != 0 {
                let mut p = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut p);
                }
                let (sx, sy) = (info.PointerPosition.Position.x + out.desk.left, info.PointerPosition.Position.y + out.desk.top);
                stats.cursor_check = Some(format!(
                    "duplication position {sx},{sy} (visible {}), hotspot {},{}, GetCursorPos {},{}",
                    info.PointerPosition.Visible.as_bool(),
                    s.hot_x,
                    s.hot_y,
                    p.x,
                    p.y
                ));
            }
            match writer.add_shape(s) {
                Ok(id) => cursor.shape = id,
                Err(e) => {
                    warning = Some(format!("recording file: {e}"));
                    break;
                }
            }
        }
        if !image {
            stats.pointer_only += 1;
        }
        if !have_image {
            continue;
        }

        let raw = if image {
            info.LastPresentTime
        } else if info.LastMouseUpdateTime != 0 {
            info.LastMouseUpdateTime
        } else {
            qpc_now()
        };
        let t_us = qpc_us(raw.max(floor_qpc) - t0 - paused_qpc, freq);
        let hint: Vec<PixRect> = boxes.iter().map(|b| geo.to_region(b)).collect();
        let pi = match writer.push(t_us, &cur, if was_full { None } else { Some(&hint) }, cursor, false) {
            Ok(pi) => pi,
            Err(e) => {
                warning = Some(format!("recording file: {e}"));
                break;
            }
        };
        if pi.written {
            stats.written += 1;
            stats.keys += pi.key as u64;
            if !boxes.is_empty() {
                timing.diff_us = pi.diff_us;
                timing.encode_us = pi.encode_us;
                timing.write_us = pi.write_us;
                timing.bytes = pi.bytes as u32;
                timing.key = pi.key;
                stats.timings.push(timing);
            }
            let mut l = ctl.live.lock().unwrap();
            l.frames = writer.frames() as u64;
            l.bytes = writer.bytes();
        } else if image {
            stats.unchanged += 1;
        }
    }

    if ctl.state.load(Ordering::SeqCst) == CANCEL {
        return Err("cancelled".into());
    }
    if !have_image {
        return Err(warning.unwrap_or_else(|| "no frame was captured".into()));
    }
    if pause_start.is_none() {
        keep_clicks(&mut writer, clicks.take(), paused_qpc, floor_qpc);
    }
    drop(clicks);
    let paused_now = pause_start.map_or(0, |p| qpc_now() - p);
    let end_us = qpc_us(qpc_now() - t0 - paused_qpc - paused_now, freq);
    let mut rec = writer.finish(end_us).map_err(|e| format!("recording file: {e}"))?;
    rec.scale = spec.scale.max(0.5);
    Ok(Outcome { rec, stats, last: cur, warning })
}

/// New duplication after access was lost. `Ok(None)`: not available yet (secure desktop).
/// `Err`: the monitor changed (resolution, rotation, gone), so the recording ends.
fn reopen(out: &Output, dev: &ID3D11Device) -> Result<Option<IDXGIOutputDuplication>, String> {
    unsafe {
        let desc = out.output.GetDesc().map_err(|_| "the monitor was disconnected".to_string())?;
        if desc.DesktopCoordinates != out.desk || desc.Rotation != out.rot {
            return Err("the display settings changed".into());
        }
        Ok(out.output.DuplicateOutput(dev).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clicks_land_in_region_pixels_on_the_recording_clock() {
        let freq = 1_000_000; // QPC ticks are microseconds here
        let (t0, origin, size) = (5_000_000i64, (100, 50), (200usize, 100usize));
        let at = |x, y, qpc| RawClick { qpc, x, y, secondary: false };
        let c = place_click(&at(150, 60, t0 + 2_000_000), origin, size, t0, freq, (0, t0)).unwrap();
        assert_eq!((c.x, c.y, c.t_us), (50, 10, 2_000_000));
        // A pause of 0.5 s before it: the recording's clock is behind by that much.
        let c = place_click(&at(150, 60, t0 + 2_000_000), origin, size, t0, freq, (500_000, t0 + 1_800_000)).unwrap();
        assert_eq!(c.t_us, 1_500_000);
        // During that pause (before the resume), and outside the region: dropped.
        assert!(place_click(&at(150, 60, t0 + 1_700_000), origin, size, t0, freq, (500_000, t0 + 1_800_000)).is_none());
        assert!(place_click(&at(300, 60, t0 + 2_000_000), origin, size, t0, freq, (0, t0)).is_none(), "right edge is outside");
        assert!(place_click(&at(99, 60, t0 + 2_000_000), origin, size, t0, freq, (0, t0)).is_none());
        assert!(place_click(&at(299, 149, t0), origin, size, t0, freq, (0, t0)).is_some(), "last pixel is inside");
    }

    /// A texture as Desktop Duplication delivers it (unrotated), with row padding.
    fn texture(tw: usize, th: usize, pitch: usize) -> Vec<u8> {
        let mut v = vec![0u8; pitch * th];
        for y in 0..th {
            for x in 0..tw {
                let o = y * pitch + x * 4;
                v[o..o + 4].copy_from_slice(&[(x % 251) as u8, (y % 241) as u8, ((x * 7 + y * 3) % 239) as u8, 0]);
            }
        }
        v
    }

    /// Region capture (full box and arbitrary dirty boxes) must agree with the whole-monitor
    /// rotation in `capture::rotate_copy`, which the harness checks against the screen.
    #[test]
    fn rotated_regions_match_rotate_copy() {
        let (dw, dh) = (96i32, 64i32); // desktop orientation
        let desk = RECT { left: -200, top: 40, right: -200 + dw, bottom: 40 + dh };
        let region = RECT { left: desk.left + 13, top: desk.top + 7, right: desk.left + 13 + 50, bottom: desk.top + 7 + 41 };
        for rot in [DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270] {
            let g = Geometry::new(desk, rot, &region).unwrap();
            let (tw, th) = (g.tw as usize, g.th as usize);
            let pitch = tw * 4 + 32;
            let tex = texture(tw, th, pitch);
            let (whole, ww, wh) = crate::capture::rotate_copy(&tex, pitch, tw, th, rot);
            assert_eq!((ww as i32, wh as i32), (dw, dh));
            // The staging texture holds the region box of the texture.
            let sp = g.bw as usize * 4;
            let mut stage = vec![0u8; sp * g.bh as usize];
            for y in 0..g.bh as usize {
                let s = (g.bt as usize + y) * pitch + g.bl as usize * 4;
                stage[y * sp..(y + 1) * sp].copy_from_slice(&tex[s..s + sp]);
            }
            let mut full = vec![0u8; g.rw * g.rh * 4];
            blit(&stage, sp, &g.full(), &g, &mut full, 4);
            for y in 0..g.rh {
                for x in 0..g.rw {
                    let a = (y * g.rw + x) * 4;
                    let b = ((y + g.y0 as usize) * dw as usize + x + g.x0 as usize) * 4;
                    assert_eq!(full[a..a + 3], whole[b..b + 3], "{rot:?} pixel {x},{y}");
                    assert_eq!(full[a + 3], 255);
                }
            }
            // A dirty texture rectangle: clipped, copied alone, it lands exactly on to_region().
            let dirty = RECT { left: g.bl as i32 - 5, top: g.bt as i32 + 3, right: g.bl as i32 + 17, bottom: g.bt as i32 + 30 };
            let b = g.clip(&dirty).unwrap();
            let mut part = vec![0u8; g.rw * g.rh * 4];
            blit(&stage, sp, &b, &g, &mut part, 1);
            let r = g.to_region(&b);
            for y in 0..g.rh {
                for x in 0..g.rw {
                    let a = (y * g.rw + x) * 4;
                    let inside = x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h;
                    if inside {
                        assert_eq!(part[a..a + 4], full[a..a + 4], "{rot:?} inside {x},{y}");
                    } else {
                        assert_eq!(part[a + 3], 0, "{rot:?} outside {x},{y} written");
                    }
                }
            }
        }
    }
}
