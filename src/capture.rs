//! Screen capture of the whole virtual desktop, frozen at hotkey time, straight into a GPU
//! bitmap. Uses DXGI Desktop Duplication per output (a few ms, no CPU round trip on the
//! render GPU); outputs that can't be duplicated fall back to GDI BitBlt.
//! Also collects monitor layout and visible window rectangles for snapping.

use std::ffi::c_void;

use windows::core::{Interface, Result, BOOL};
use windows::Win32::Foundation::{HWND, LPARAM, LUID, POINT, RECT};

use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Matrix3x2;

use crate::gfx::Gfx;
use crate::util::{Color, Pt, Rect};

#[derive(Clone, Copy, Debug)]
pub struct Monitor {
    /// Monitor rect in overlay coordinates (relative to the virtual screen origin).
    pub rect: Rect,
    /// Work area (excludes taskbar) in overlay coordinates.
    pub work: Rect,
    /// DPI scale (1.0 = 96 DPI).
    pub scale: f32,
}

pub struct Capture {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    /// The frozen desktop, opaque, overlay coordinates.
    pub shot: ID2D1Bitmap1,
    pub monitors: Vec<Monitor>,
    /// Snappable window rectangles in overlay coordinates, topmost first.
    pub windows: Vec<Rect>,
    /// Which path produced each output (for diagnostics).
    #[allow(dead_code)]
    pub sources: Vec<&'static str>,
}

/// Keeps one D3D11 device per secondary GPU (hybrid laptops drive some monitors from the
/// iGPU), so duplicating those outputs doesn't pay device creation on every snip.
#[derive(Default)]
pub struct Duplicator {
    devices: Vec<(LUID, ID3D11Device, ID3D11DeviceContext)>,
}

fn luid_eq(a: LUID, b: LUID) -> bool {
    a.LowPart == b.LowPart && a.HighPart == b.HighPart
}

impl Duplicator {
    /// Pre-creates devices for every adapter that has a monitor attached.
    pub fn warm(&mut self, g: &Gfx) {
        unsafe {
            let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return };
            let main = main_luid(g);
            let mut i = 0;
            while let Ok(adapter) = factory.EnumAdapters1(i) {
                i += 1;
                if adapter.EnumOutputs(0).is_err() {
                    continue;
                }
                if let Ok(d) = adapter.GetDesc1() {
                    if !main.is_some_and(|m| luid_eq(m, d.AdapterLuid)) {
                        let _ = self.device_for(&adapter, d.AdapterLuid);
                    }
                }
            }
        }
    }

    fn device_for(&mut self, adapter: &IDXGIAdapter1, luid: LUID) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
        if let Some((_, d, c)) = self.devices.iter().find(|(l, _, _)| luid_eq(*l, luid)) {
            if unsafe { d.GetDeviceRemovedReason() }.is_ok() {
                return Ok((d.clone(), c.clone()));
            }
        }
        self.devices.retain(|(l, _, _)| !luid_eq(*l, luid));
        let mut dev = None;
        let mut ctx = None;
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
        let (dev, ctx) = (dev.unwrap(), ctx.unwrap());
        self.devices.push((luid, dev.clone(), ctx.clone()));
        Ok((dev, ctx))
    }
}

fn main_luid(g: &Gfx) -> Option<LUID> {
    unsafe {
        let dxgi: IDXGIDevice = g.d3d.cast().ok()?;
        Some(dxgi.GetAdapter().ok()?.GetDesc().ok()?.AdapterLuid)
    }
}

/// Texture → desktop transform for a (possibly rotated) output, then offset into overlay space.
fn output_transform(rot: DXGI_MODE_ROTATION, dw: f32, dh: f32, ox: f32, oy: f32) -> Matrix3x2 {
    let (m11, m12, m21, m22, m31, m32) = match rot {
        DXGI_MODE_ROTATION_ROTATE90 => (0.0, 1.0, -1.0, 0.0, dw, 0.0),
        DXGI_MODE_ROTATION_ROTATE180 => (-1.0, 0.0, 0.0, -1.0, dw, dh),
        DXGI_MODE_ROTATION_ROTATE270 => (0.0, -1.0, 1.0, 0.0, 0.0, dh),
        _ => (1.0, 0.0, 0.0, 1.0, 0.0, 0.0),
    };
    Matrix3x2 { M11: m11, M12: m12, M21: m21, M22: m22, M31: m31 + ox, M32: m32 + oy }
}

impl Capture {
    pub fn grab(g: &Gfx, dup: &mut Duplicator, window_detection: bool) -> Result<Capture> {
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
            )
        };
        let _t0 = std::time::Instant::now();
        let lap = |_what: &str| {
            #[cfg(feature = "devtools")]
            crate::devtools::note(&format!("    {_what}: {:.1} ms", _t0.elapsed().as_secs_f64() * 1000.0));
        };
        let monitors = enum_monitors(vx, vy);
        lap("monitors");
        let mut layers: Vec<(ID2D1Bitmap1, Matrix3x2)> = Vec::new();
        let mut covered: Vec<Rect> = Vec::new();
        let mut sources = Vec::new();

        // 1) Start a duplication on every output (on the GPU that drives it).
        struct Pending {
            dup: Option<IDXGIOutputDuplication>,
            cpu: Option<(ID3D11Device, ID3D11DeviceContext)>,
            screen: RECT,
            dest: Rect,
            rot: DXGI_MODE_ROTATION,
            bmp: Option<ID2D1Bitmap1>,
        }
        let mut pending: Vec<Pending> = Vec::new();
        unsafe {
            if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
                let main = main_luid(g);
                let mut ai = 0;
                while let Ok(adapter) = factory.EnumAdapters1(ai) {
                    ai += 1;
                    let Ok(adesc) = adapter.GetDesc1() else { continue };
                    let is_main = main.is_some_and(|m| luid_eq(m, adesc.AdapterLuid));
                    let mut oi = 0;
                    while let Ok(output) = adapter.EnumOutputs(oi) {
                        oi += 1;
                        let Ok(od) = output.GetDesc() else { continue };
                        if !od.AttachedToDesktop.as_bool() {
                            continue;
                        }
                        let r = od.DesktopCoordinates;
                        let dest = Rect::new(
                            (r.left - vx) as f32,
                            (r.top - vy) as f32,
                            (r.right - vx) as f32,
                            (r.bottom - vy) as f32,
                        );
                        let mut p = Pending { dup: None, cpu: None, screen: r, dest, rot: od.Rotation, bmp: None };
                        if let Ok(o1) = output.cast::<IDXGIOutput1>() {
                            if is_main {
                                p.dup = o1.DuplicateOutput(&g.d3d).ok();
                            } else if let Ok((dev, ctx)) = dup.device_for(&adapter, adesc.AdapterLuid) {
                                p.dup = o1.DuplicateOutput(&dev).ok();
                                p.cpu = Some((dev, ctx));
                            }
                        }
                        pending.push(p);
                    }
                }
            }
        }

        lap("duplications created");
        // 2) A fresh duplication first reports pointer-only frames; the real desktop image
        //    follows within a frame or two. Poll all outputs round-robin until each has one.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        loop {
            let mut waiting = false;
            for p in pending.iter_mut().filter(|p| p.bmp.is_none()) {
                // Some(Some(bmp)) = got it, Some(None) = give up on DXGI, None = keep waiting.
                let got: Option<Option<ID2D1Bitmap1>> = {
                    let Some(d) = &p.dup else { continue };
                    match acquire(d, 1) {
                        Ok(Some(frame)) => {
                            let bmp = match &p.cpu {
                                None => frame_to_bitmap_main(g, &frame.tex),
                                Some((dev, ctx)) => frame_to_bitmap_cpu(g, &frame.tex, dev, ctx),
                            };
                            drop(frame);
                            Some(bmp.ok())
                        }
                        Ok(None) => None,
                        Err(_) => Some(None),
                    }
                };
                match got {
                    Some(Some(b)) => p.bmp = Some(b),
                    Some(None) => p.dup = None,
                    None => waiting = true,
                }
            }
            if !waiting || std::time::Instant::now() >= deadline {
                break;
            }
        }

        lap("frames acquired");
        // 3) Outputs that didn't deliver an image fall back to GDI.
        for p in pending {
            match p.bmp {
                Some(bmp) => {
                    layers.push((bmp, output_transform(p.rot, p.dest.w(), p.dest.h(), p.dest.x0, p.dest.y0)));
                    sources.push(if p.cpu.is_some() { "dxgi-cpu" } else { "dxgi" });
                    covered.push(p.dest);
                }
                None => {
                    if let Ok(bmp) = gdi_grab(g, p.screen) {
                        layers.push((bmp, Matrix3x2::translation(p.dest.x0, p.dest.y0)));
                        sources.push("gdi");
                        covered.push(p.dest);
                    }
                }
            }
        }
        // Any monitor DXGI didn't report (shouldn't happen) is grabbed with GDI.
        for m in &monitors {
            if !covered.iter().any(|c| c.intersect(&m.rect).is_some_and(|i| i.w() * i.h() > m.rect.w() * m.rect.h() * 0.5)) {
                let r = RECT {
                    left: m.rect.x0 as i32 + vx,
                    top: m.rect.y0 as i32 + vy,
                    right: m.rect.x1 as i32 + vx,
                    bottom: m.rect.y1 as i32 + vy,
                };
                if let Ok(bmp) = gdi_grab(g, r) {
                    layers.push((bmp, Matrix3x2::translation(m.rect.x0, m.rect.y0)));
                    sources.push("gdi");
                }
            }
        }

        lap("fallbacks");
        // Compose all outputs into one opaque bitmap.
        let shot = g.target_bitmap(vw as u32, vh as u32)?;
        unsafe {
            g.ctx.SetTarget(&shot);
            g.ctx.BeginDraw();
            g.clear(Color::hex(0x000000));
            for (bmp, m) in &layers {
                g.ctx.SetTransform(m);
                g.ctx.DrawBitmap(bmp, None, 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None);
            }
            g.ctx.SetTransform(&Matrix3x2::identity());
            let end = g.ctx.EndDraw(None, None);
            g.ctx.SetTarget(None::<&ID2D1Image>);
            end?;
        }

        lap("composed");
        let windows = if window_detection { enum_windows(vx, vy, vw, vh) } else { Vec::new() };
        lap("windows enumerated");
        Ok(Capture {
            origin_x: vx,
            origin_y: vy,
            width: vw as u32,
            height: vh as u32,
            shot,
            monitors,
            windows,
            sources,
        })
    }

    /// Monitors and windows only, no image: picking a recording area over the live screen.
    /// (`shot` is a 1×1 placeholder.)
    pub fn layout(g: &Gfx) -> Result<Capture> {
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
            )
        };
        Ok(Capture {
            origin_x: vx,
            origin_y: vy,
            width: vw as u32,
            height: vh as u32,
            shot: g.target_bitmap(1, 1)?,
            monitors: enum_monitors(vx, vy),
            windows: enum_windows(vx, vy, vw, vh),
            sources: Vec::new(),
        })
    }

    pub fn bounds(&self) -> Rect {
        Rect::new(0.0, 0.0, self.width as f32, self.height as f32)
    }


    pub fn monitor_at(&self, p: Pt) -> Monitor {
        if let Some(m) = self.monitors.iter().find(|m| m.rect.contains(p)) {
            return *m;
        }
        // Nearest monitor by distance to its rectangle.
        let mut best = None;
        let mut best_d = f32::MAX;
        for m in &self.monitors {
            let dx = (m.rect.x0 - p.x).max(0.0).max(p.x - m.rect.x1);
            let dy = (m.rect.y0 - p.y).max(0.0).max(p.y - m.rect.y1);
            let d = dx * dx + dy * dy;
            if d < best_d {
                best_d = d;
                best = Some(*m);
            }
        }
        best.unwrap_or(Monitor { rect: self.bounds(), work: self.bounds(), scale: 1.0 })
    }

    /// The topmost window under `p`, or the monitor if no window is there.
    pub fn snap_rect_at(&self, p: Pt) -> Rect {
        for w in &self.windows {
            if w.contains(p) {
                return *w;
            }
        }
        self.monitor_at(p).rect
    }

    /// Mosaic used by the pixelate tool: the capture downscaled by `block` on the GPU, so
    /// each texel is (approximately) the average color of a block×block cell.
    pub fn mosaic(&self, g: &Gfx, block: u32) -> Result<ID2D1Bitmap1> {
        let cols = self.width.div_ceil(block);
        let rows = self.height.div_ceil(block);
        let target = g.target_bitmap(cols, rows)?;
        let k = 1.0 / block as f32;
        unsafe {
            g.ctx.SetTarget(&target);
            g.ctx.BeginDraw();
            g.ctx.SetTransform(&Matrix3x2::identity());
            let dst = Rect::new(0.0, 0.0, self.width as f32 * k, self.height as f32 * k);
            g.ctx.DrawBitmap(
                &self.shot,
                Some(&dst.d2d()),
                1.0,
                D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                None,
                None,
            );
            let end = g.ctx.EndDraw(None, None);
            g.ctx.SetTarget(None::<&ID2D1Image>);
            end?;
        }
        Ok(target)
    }
}

/// An acquired duplication frame; released on drop.
struct Frame<'a> {
    dup: &'a IDXGIOutputDuplication,
    tex: ID3D11Texture2D,
}

impl Drop for Frame<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.dup.ReleaseFrame();
        }
    }
}

/// Returns a frame that carries a desktop image, `None` if none is ready yet.
fn acquire(dup: &IDXGIOutputDuplication, timeout_ms: u32) -> Result<Option<Frame<'_>>> {
    unsafe {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        match dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) => return Err(e),
        }
        if info.LastPresentTime == 0 {
            // Pointer-only update: no desktop image in this frame yet.
            let _ = dup.ReleaseFrame();
            return Ok(None);
        }
        match res.map(|r| r.cast::<ID3D11Texture2D>()) {
            Some(Ok(tex)) => Ok(Some(Frame { dup, tex })),
            _ => {
                let _ = dup.ReleaseFrame();
                Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))
            }
        }
    }
}

fn check_format(tex: &ID3D11Texture2D) -> Result<D3D11_TEXTURE2D_DESC> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut desc) };
    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
        return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_NOTIMPL));
    }
    Ok(desc)
}

/// Output driven by the render GPU: copy the frame texture and wrap it as a D2D bitmap.
fn frame_to_bitmap_main(g: &Gfx, tex: &ID3D11Texture2D) -> Result<ID2D1Bitmap1> {
    unsafe {
        let desc = check_format(tex)?;
        let copy_desc = D3D11_TEXTURE2D_DESC {
            Width: desc.Width,
            Height: desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut copy = None;
        g.d3d.CreateTexture2D(&copy_desc, None, Some(&mut copy))?;
        let copy = copy.unwrap();
        g.d3d.GetImmediateContext()?.CopyResource(&copy, tex);
        let surface: IDXGISurface = copy.cast()?;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: windows::Win32::Graphics::Direct2D::Common::D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: windows::Win32::Graphics::Direct2D::Common::D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            ..Default::default()
        };
        g.ctx.CreateBitmapFromDxgiSurface(&surface, Some(&props))
    }
}

/// Output driven by another GPU: read back through a staging texture there and upload to
/// the render GPU.
fn frame_to_bitmap_cpu(g: &Gfx, tex: &ID3D11Texture2D, dev: &ID3D11Device, ctx: &ID3D11DeviceContext) -> Result<ID2D1Bitmap1> {
    unsafe {
        let desc = check_format(tex)?;
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: desc.Width,
            Height: desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        dev.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
        let staging = staging.unwrap();
        ctx.CopyResource(&staging, tex);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let len = (mapped.RowPitch * desc.Height) as usize;
        let data = std::slice::from_raw_parts(mapped.pData as *const u8, len);
        let bmp = g.bitmap_bgrx(desc.Width, desc.Height, data, mapped.RowPitch);
        ctx.Unmap(&staging, 0);
        bmp
    }
}

/// One monitor captured straight to CPU memory (the "capture screen" hotkey).
pub struct MonitorShot {
    /// Top-down BGRA rows in desktop orientation, stride = w * 4.
    pub bgra: Vec<u8>,
    pub w: u32,
    pub h: u32,
    /// Monitor rectangle and work area in screen coordinates.
    #[allow(dead_code)]
    pub rect: Rect,
    pub work: Rect,
    pub scale: f32,
    #[allow(dead_code)]
    pub source: &'static str,
}

/// Captures the monitor that contains `pt` (screen coordinates). Uses Desktop Duplication
/// on the GPU that drives that monitor and reads the frame back once; nothing goes through
/// Direct2D. Falls back to GDI.
pub fn grab_monitor(g: &Gfx, dup: &mut Duplicator, pt: POINT) -> Result<MonitorShot> {
    let _t0 = std::time::Instant::now();
    let lap = |_what: &str| {
        #[cfg(feature = "devtools")]
        crate::devtools::note(&format!("    {_what}: {:.1} ms", _t0.elapsed().as_secs_f64() * 1000.0));
    };
    let (hmon, mi, scale) = unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL));
        }
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        (hmon, mi, dx as f32 / 96.0)
    };
    let conv = |r: RECT| Rect::new(r.left as f32, r.top as f32, r.right as f32, r.bottom as f32);
    let (rect, work) = (conv(mi.rcMonitor), conv(mi.rcWork));
    let shot = |bgra: Vec<u8>, w: u32, h: u32, source: &'static str| MonitorShot { bgra, w, h, rect, work, scale, source };

    if let Some((bgra, w, h)) = duplicate_monitor(g, dup, hmon, &lap) {
        lap("read back");
        return Ok(shot(bgra, w, h, "dxgi"));
    }
    let bgra = gdi_pixels(mi.rcMonitor)?;
    lap("gdi");
    let (w, h) = ((mi.rcMonitor.right - mi.rcMonitor.left) as u32, (mi.rcMonitor.bottom - mi.rcMonitor.top) as u32);
    Ok(shot(bgra, w, h, "gdi"))
}

fn duplicate_monitor(g: &Gfx, dup: &mut Duplicator, hmon: HMONITOR, lap: &dyn Fn(&str)) -> Option<(Vec<u8>, u32, u32)> {
    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory1>().ok()?;
        let main = main_luid(g);
        let mut ai = 0;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            ai += 1;
            let Ok(adesc) = adapter.GetDesc1() else { continue };
            let mut oi = 0;
            while let Ok(output) = adapter.EnumOutputs(oi) {
                oi += 1;
                let Ok(od) = output.GetDesc() else { continue };
                if od.Monitor != hmon {
                    continue;
                }
                let o1 = output.cast::<IDXGIOutput1>().ok()?;
                let (dev, ctx) = if main.is_some_and(|m| luid_eq(m, adesc.AdapterLuid)) {
                    (g.d3d.clone(), g.d3d.GetImmediateContext().ok()?)
                } else {
                    dup.device_for(&adapter, adesc.AdapterLuid).ok()?
                };
                let d = o1.DuplicateOutput(&dev).ok()?;
                lap("duplication created");
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
                loop {
                    match acquire(&d, 2) {
                        Ok(Some(frame)) => {
                            lap("frame acquired");
                            return read_frame(&frame.tex, &dev, &ctx, od.Rotation).ok();
                        }
                        Ok(None) if std::time::Instant::now() < deadline => continue,
                        _ => return None,
                    }
                }
            }
        }
        None
    }
}

/// Copies a duplication frame to a staging texture on its own GPU and reads it into
/// desktop orientation.
fn read_frame(tex: &ID3D11Texture2D, dev: &ID3D11Device, ctx: &ID3D11DeviceContext, rot: DXGI_MODE_ROTATION) -> Result<(Vec<u8>, u32, u32)> {
    unsafe {
        let desc = check_format(tex)?;
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: desc.Width,
            Height: desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        dev.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
        let staging = staging.unwrap();
        ctx.CopyResource(&staging, tex);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let pitch = mapped.RowPitch as usize;
        let src = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * desc.Height as usize);
        let out = rotate_copy(src, pitch, desc.Width as usize, desc.Height as usize, rot);
        ctx.Unmap(&staging, 0);
        Ok(out)
    }
}

/// Texture → desktop orientation (same mapping as `output_transform`), in cache-friendly
/// tiles for the 90°/270° cases.
pub(crate) fn rotate_copy(src: &[u8], pitch: usize, sw: usize, sh: usize, rot: DXGI_MODE_ROTATION) -> (Vec<u8>, u32, u32) {
    let px = |x: usize, y: usize| -> [u8; 4] {
        let o = y * pitch + x * 4;
        [src[o], src[o + 1], src[o + 2], src[o + 3]]
    };
    match rot {
        DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270 => {
            let (dw, dh) = (sh, sw);
            let mut out = vec![0u8; dw * dh * 4];
            const T: usize = 32;
            for ty in (0..dh).step_by(T) {
                for tx in (0..dw).step_by(T) {
                    for dy in ty..(ty + T).min(dh) {
                        for dx in tx..(tx + T).min(dw) {
                            // 90°: texture (sx, sy) → desktop (dw-1-sy, sx); 270°: → (sy, dh-1-sx).
                            let (sx, sy) = if rot == DXGI_MODE_ROTATION_ROTATE90 { (dy, dw - 1 - dx) } else { (dh - 1 - dy, dx) };
                            let o = (dy * dw + dx) * 4;
                            out[o..o + 4].copy_from_slice(&px(sx, sy));
                        }
                    }
                }
            }
            (out, dw as u32, dh as u32)
        }
        DXGI_MODE_ROTATION_ROTATE180 => {
            let mut out = vec![0u8; sw * sh * 4];
            for y in 0..sh {
                for x in 0..sw {
                    let o = (y * sw + x) * 4;
                    out[o..o + 4].copy_from_slice(&px(sw - 1 - x, sh - 1 - y));
                }
            }
            (out, sw as u32, sh as u32)
        }
        _ => {
            let row = sw * 4;
            let mut out = vec![0u8; row * sh];
            for y in 0..sh {
                out[y * row..(y + 1) * row].copy_from_slice(&src[y * pitch..y * pitch + row]);
            }
            (out, sw as u32, sh as u32)
        }
    }
}

/// GDI capture of one desktop rectangle (screen coordinates) as top-down BGRA.
fn gdi_pixels(r: RECT) -> Result<Vec<u8>> {
    let (w, h) = ((r.right - r.left).max(1), (r.bottom - r.top).max(1));
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbm = CreateDIBSection(Some(screen), &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        let result = match hbm {
            Ok(hbm) => {
                let old = SelectObject(mem, hbm.into());
                let blt = BitBlt(mem, 0, 0, w, h, Some(screen), r.left, r.top, SRCCOPY | CAPTUREBLT);
                SelectObject(mem, old);
                let _ = GdiFlush();
                let res = blt.map(|_| std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec());
                let _ = DeleteObject(hbm.into());
                res
            }
            Err(e) => Err(e),
        };
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        result
    }
}

/// GDI fallback for one desktop rectangle (screen coordinates).
fn gdi_grab(g: &Gfx, r: RECT) -> Result<ID2D1Bitmap1> {
    let (w, h) = ((r.right - r.left).max(1), (r.bottom - r.top).max(1));
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbm = CreateDIBSection(Some(screen), &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        let result = match hbm {
            Ok(hbm) => {
                let old = SelectObject(mem, hbm.into());
                let blt = BitBlt(mem, 0, 0, w, h, Some(screen), r.left, r.top, SRCCOPY);
                SelectObject(mem, old);
                let _ = GdiFlush();
                let res = blt.and_then(|_| {
                    let px = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
                    g.bitmap_bgrx(w as u32, h as u32, px, (w * 4) as u32)
                });
                let _ = DeleteObject(hbm.into());
                res
            }
            Err(e) => Err(e),
        };
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        result
    }
}

/// Whole virtual desktop through GDI only (diagnostics / comparison).
#[cfg(feature = "devtools")]
pub fn gdi_full(g: &Gfx) -> Result<ID2D1Bitmap1> {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        gdi_grab(g, RECT { left: vx, top: vy, right: vx + vw, bottom: vy + vh })
    }
}

fn enum_monitors(vx: i32, vy: i32) -> Vec<Monitor> {
    unsafe extern "system" fn cb(hm: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let list = &mut *(data.0 as *mut Vec<HMONITOR>);
        list.push(hm);
        BOOL(1)
    }
    let mut handles: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut handles as *mut _ as isize));
    }
    let mut out = Vec::new();
    for hm in handles {
        unsafe {
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(hm, &mut mi).as_bool() {
                continue;
            }
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(hm, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let conv = |r: RECT| {
                Rect::new(
                    (r.left - vx) as f32,
                    (r.top - vy) as f32,
                    (r.right - vx) as f32,
                    (r.bottom - vy) as f32,
                )
            };
            out.push(Monitor { rect: conv(mi.rcMonitor), work: conv(mi.rcWork), scale: dx as f32 / 96.0 });
        }
    }
    out
}

struct EnumCtx {
    out: Vec<Rect>,
    pid: u32,
    vx: i32,
    vy: i32,
    bounds: Rect,
}

fn enum_windows(vx: i32, vy: i32, vw: i32, vh: i32) -> Vec<Rect> {
    unsafe extern "system" fn cb(hwnd: HWND, data: LPARAM) -> BOOL {
        let ctx = &mut *(data.0 as *mut EnumCtx);
        if let Some(r) = window_rect(hwnd, ctx.pid) {
            let r = Rect::new(
                (r.left - ctx.vx) as f32,
                (r.top - ctx.vy) as f32,
                (r.right - ctx.vx) as f32,
                (r.bottom - ctx.vy) as f32,
            );
            if let Some(r) = r.intersect(&ctx.bounds) {
                if r.w() >= 8.0 && r.h() >= 8.0 {
                    ctx.out.push(r);
                }
            }
        }
        BOOL(1)
    }
    let mut ctx = EnumCtx {
        out: Vec::new(),
        pid: unsafe { GetCurrentProcessId() },
        vx,
        vy,
        bounds: Rect::new(0.0, 0.0, vw as f32, vh as f32),
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut _ as isize));
    }
    ctx.out
}

unsafe fn window_rect(hwnd: HWND, own_pid: u32) -> Option<RECT> {
    if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
        return None;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == own_pid {
        return None;
    }
    let ex = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
    if ex.contains(WS_EX_TRANSPARENT) {
        return None; // click-through overlays (game bars, GPU overlays, ...)
    }
    if ex.contains(WS_EX_LAYERED) {
        let mut alpha = 255u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        if GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).is_ok()
            && flags.contains(LWA_ALPHA)
            && alpha == 0
        {
            return None;
        }
    }
    let mut cloaked = 0u32;
    if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut c_void, 4).is_ok() && cloaked != 0 {
        return None;
    }
    let mut class = [0u16; 64];
    let n = GetClassNameW(hwnd, &mut class) as usize;
    let class = String::from_utf16_lossy(&class[..n]);
    if class == "Progman" || class == "WorkerW" {
        return None; // desktop: fall back to monitor snapping
    }
    let mut r = RECT::default();
    if DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut r as *mut _ as *mut c_void,
        std::mem::size_of::<RECT>() as u32,
    )
    .is_err()
    {
        GetWindowRect(hwnd, &mut r).ok()?;
    }
    if r.right - r.left <= 0 || r.bottom - r.top <= 0 {
        return None;
    }
    Some(r)
}
