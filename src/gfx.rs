//! GPU plumbing: one D3D11 device, one Direct2D device context and one DirectComposition
//! device shared by every window, plus drawing helpers used by the overlay and the toast.
//!
//! Windows are WS_EX_NOREDIRECTIONBITMAP and get a premultiplied-alpha composition swap
//! chain, so nothing ever flashes white and fades are real transparency.

use std::cell::RefCell;
use std::collections::HashMap;

use windows::core::{Interface, Result, PCWSTR};
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows_numerics::Matrix3x2;

use crate::icons::{Icon, IconSet};
use crate::util::{utf16, wide, Color, Pt, Rect};

pub struct Gfx {
    pub d3d: ID3D11Device,
    pub dxgi_factory: IDXGIFactory2,
    pub factory: ID2D1Factory1,
    pub ctx: ID2D1DeviceContext,
    pub dwrite: IDWriteFactory,
    pub dcomp: IDCompositionDevice,
    pub brush: ID2D1SolidColorBrush,
    pub round: ID2D1StrokeStyle1,
    pub dash: ID2D1StrokeStyle1,
    pub ui_font: Vec<u16>,
    pub display_font: Vec<u16>,
    pub icons: IconSet,
    formats: RefCell<HashMap<(u32, i32, bool), IDWriteTextFormat>>,
    checkers: RefCell<HashMap<(bool, u32), ID2D1BitmapBrush1>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

pub const W_REGULAR: DWRITE_FONT_WEIGHT = DWRITE_FONT_WEIGHT_NORMAL;
pub const W_MEDIUM: DWRITE_FONT_WEIGHT = DWRITE_FONT_WEIGHT_MEDIUM;
pub const W_SEMIBOLD: DWRITE_FONT_WEIGHT = DWRITE_FONT_WEIGHT_SEMI_BOLD;
pub const W_BOLD: DWRITE_FONT_WEIGHT = DWRITE_FONT_WEIGHT_BOLD;

impl Gfx {
    pub fn new() -> Result<Gfx> {
        unsafe {
            let d3d = create_d3d_device()?;
            let dxgi_device: IDXGIDevice = d3d.cast()?;
            if let Ok(d1) = dxgi_device.cast::<IDXGIDevice1>() {
                let _ = d1.SetMaximumFrameLatency(1);
            }
            let dxgi_factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let device = factory.CreateDevice(&dxgi_device)?;
            let ctx = device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            ctx.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
            ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)?;
            let brush = ctx.CreateSolidColorBrush(&Color::hex(0xFFFFFF).d2d(), None)?;

            let stroke = |cap: D2D1_CAP_STYLE, dash: D2D1_DASH_STYLE, fixed: bool| {
                let props = D2D1_STROKE_STYLE_PROPERTIES1 {
                    startCap: cap,
                    endCap: cap,
                    dashCap: cap,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    miterLimit: 10.0,
                    dashStyle: dash,
                    dashOffset: 0.0,
                    transformType: if fixed {
                        D2D1_STROKE_TRANSFORM_TYPE_FIXED
                    } else {
                        D2D1_STROKE_TRANSFORM_TYPE_NORMAL
                    },
                };
                factory.CreateStrokeStyle(&props, None)
            };
            let round = stroke(D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_SOLID, false)?;
            let dash = factory.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES1 {
                    startCap: D2D1_CAP_STYLE_FLAT,
                    endCap: D2D1_CAP_STYLE_FLAT,
                    dashCap: D2D1_CAP_STYLE_FLAT,
                    lineJoin: D2D1_LINE_JOIN_MITER,
                    miterLimit: 10.0,
                    dashStyle: D2D1_DASH_STYLE_CUSTOM,
                    dashOffset: 0.0,
                    transformType: D2D1_STROKE_TRANSFORM_TYPE_NORMAL,
                },
                Some(&[4.0, 3.0]),
            )?;

            let ui_font = pick_font(&dwrite, &["Segoe UI Variable Text", "Segoe UI"]);
            let display_font = pick_font(&dwrite, &["Segoe UI Variable Display", "Segoe UI"]);
            let icons = IconSet::build(&factory)?;

            Ok(Gfx {
                d3d,
                dxgi_factory,
                factory,
                ctx,
                dwrite,
                dcomp,
                brush,
                round,
                dash,
                ui_font,
                display_font,
                icons,
                formats: RefCell::new(HashMap::new()),
                checkers: RefCell::new(HashMap::new()),
            })
        }
    }

    /// True once the GPU device has been lost (driver update, TDR, adapter change).
    pub fn is_lost(&self) -> bool {
        unsafe { self.d3d.GetDeviceRemovedReason().is_err() }
    }

    /// Gives the driver's scratch memory back: the upload buffers behind large bitmaps stay
    /// allocated after the bitmaps are released (about 450 MB after editing a 24 MP image)
    /// until the device is trimmed. Live resources are kept; call between frames.
    pub fn trim_memory(&self) {
        unsafe {
            let _ = self.ctx.Flush(None, None);
            if let Ok(c) = self.d3d.GetImmediateContext() {
                c.ClearState();
                c.Flush();
            }
            if let Ok(d) = self.d3d.cast::<IDXGIDevice3>() {
                d.Trim();
            }
        }
    }

    // ---------------------------------------------------------------- bitmaps

    /// Uploads BGRA pixels as an opaque bitmap (alpha ignored).
    pub fn bitmap_bgrx(&self, w: u32, h: u32, pixels: &[u8], stride: u32) -> Result<ID2D1Bitmap1> {
        unsafe {
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                ..Default::default()
            };
            self.ctx.CreateBitmap(
                D2D_SIZE_U { width: w, height: h },
                Some(pixels.as_ptr() as *const _),
                stride,
                &props,
            )
        }
    }

    /// Uploads premultiplied BGRA pixels directly (`D2D1_ALPHA_MODE_PREMULTIPLIED`).
    pub fn bitmap_pbgra(&self, w: u32, h: u32, pixels: &[u8], stride: u32) -> Result<ID2D1Bitmap1> {
        unsafe {
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                ..Default::default()
            };
            self.ctx.CreateBitmap(
                D2D_SIZE_U { width: w, height: h },
                Some(pixels.as_ptr() as *const _),
                stride,
                &props,
            )
        }
    }

    /// Downscales `src` (`w × h`) by `block` on the GPU to build a pixelation mosaic bitmap.
    pub fn mosaic_from_bitmap(&self, src: &ID2D1Bitmap1, w: u32, h: u32, block: u32) -> Result<ID2D1Bitmap1> {
        let block = block.max(2);
        let mw = w.div_ceil(block).max(1);
        let mh = h.div_ceil(block).max(1);
        let target = self.target_bitmap(mw, mh)?;
        unsafe {
            self.ctx.SetTarget(&target);
            self.ctx.BeginDraw();
            self.ctx.SetTransform(&Matrix3x2::identity());
            self.ctx.Clear(Some(&Color::hexa(0, 0.0).d2d()));
            let dst = D2D_RECT_F { left: 0.0, top: 0.0, right: w as f32 / block as f32, bottom: h as f32 / block as f32 };
            let sr = D2D_RECT_F { left: 0.0, top: 0.0, right: w as f32, bottom: h as f32 };
            self.ctx.DrawBitmap(src, Some(&dst), 1.0, D2D1_INTERPOLATION_MODE_LINEAR, Some(&sr), None);
            let end = self.ctx.EndDraw(None, None);
            self.ctx.SetTarget(None::<&ID2D1Image>);
            end?;
        }
        Ok(target)
    }

    /// Fills `r` with a cached, GPU-tiled transparency checkerboard (`cell` px squares).
    pub fn fill_checkerboard(&self, r: Rect, dark: bool, cell: u32) {
        let cell = cell.clamp(4, 32);
        let key = (dark, cell);
        let existing = self.checkers.borrow().get(&key).cloned();
        let brush = if let Some(b) = existing {
            b
        } else {
            let tile = cell * 2;
            let (a, b) = if dark {
                ([0x2B, 0x2B, 0x30, 0xFF], [0x1F, 0x1F, 0x24, 0xFF])
            } else {
                ([0xE6, 0xE6, 0xEC, 0xFF], [0xD0, 0xD0, 0xD8, 0xFF])
            };
            let mut px = vec![0u8; (tile * tile * 4) as usize];
            for y in 0..tile {
                for x in 0..tile {
                    let c = if ((x / cell) + (y / cell)).is_multiple_of(2) { a } else { b };
                    let o = ((y * tile + x) * 4) as usize;
                    px[o..o + 4].copy_from_slice(&c);
                }
            }
            let Ok(bmp) = self.bitmap_pbgra(tile, tile, &px, tile * 4) else {
                self.fill_rect(r, if dark { Color::hex(0x242428) } else { Color::hex(0xDCDCE0) });
                return;
            };
            let props = D2D1_BITMAP_BRUSH_PROPERTIES1 {
                extendModeX: D2D1_EXTEND_MODE_WRAP,
                extendModeY: D2D1_EXTEND_MODE_WRAP,
                interpolationMode: D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            };
            let Ok(br) = (unsafe { self.ctx.CreateBitmapBrush(&bmp, Some(&props), None) }) else {
                self.fill_rect(r, if dark { Color::hex(0x242428) } else { Color::hex(0xDCDCE0) });
                return;
            };
            self.checkers.borrow_mut().insert(key, br.clone());
            br
        };
        unsafe {
            brush.SetTransform(&Matrix3x2::translation(r.x0.floor(), r.y0.floor()));
            self.ctx.FillRectangle(&r.d2d(), &brush);
        }
    }

    pub fn target_bitmap(&self, w: u32, h: u32) -> Result<ID2D1Bitmap1> {
        unsafe {
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                ..Default::default()
            };
            self.ctx.CreateBitmap(D2D_SIZE_U { width: w, height: h }, None, 0, &props)
        }
    }

    pub fn readback_bitmap(&self, w: u32, h: u32) -> Result<ID2D1Bitmap1> {
        unsafe {
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            };
            self.ctx.CreateBitmap(D2D_SIZE_U { width: w, height: h }, None, 0, &props)
        }
    }

    /// Draws into a fresh offscreen bitmap and reads the BGRA (premultiplied) pixels back.
    pub fn render_offscreen(&self, w: u32, h: u32, draw: impl FnOnce()) -> Result<Vec<u8>> {
        let target = self.target_bitmap(w, h)?;
        unsafe {
            self.ctx.SetTarget(&target);
            self.ctx.BeginDraw();
            self.ctx.SetTransform(&Matrix3x2::identity());
            self.ctx.Clear(Some(&Color::hexa(0, 0.0).d2d()));
            draw();
            self.ctx.SetTransform(&Matrix3x2::identity());
            let end = self.ctx.EndDraw(None, None);
            self.ctx.SetTarget(None::<&ID2D1Image>);
            end?;
            let rb = self.readback_bitmap(w, h)?;
            rb.CopyFromBitmap(None, &target, None)?;
            let map = rb.Map(D2D1_MAP_OPTIONS_READ)?;
            let row = (w * 4) as usize;
            let mut out = vec![0u8; row * h as usize];
            for y in 0..h as usize {
                let src = std::slice::from_raw_parts(map.bits.add(y * map.pitch as usize), row);
                out[y * row..(y + 1) * row].copy_from_slice(src);
            }
            rb.Unmap()?;
            Ok(out)
        }
    }

    // ---------------------------------------------------------------- drawing

    pub fn set_transform(&self, m: Matrix3x2) {
        unsafe { self.ctx.SetTransform(&m) }
    }

    fn brush(&self, c: Color) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&c.d2d()) };
        &self.brush
    }

    pub fn clear(&self, c: Color) {
        unsafe { self.ctx.Clear(Some(&c.d2d())) }
    }

    pub fn fill_rect(&self, r: Rect, c: Color) {
        unsafe { self.ctx.FillRectangle(&r.d2d(), self.brush(c)) }
    }

    pub fn stroke_rect(&self, r: Rect, w: f32, c: Color) {
        unsafe { self.ctx.DrawRectangle(&r.d2d(), self.brush(c), w, None) }
    }

    pub fn stroke_rect_dashed(&self, r: Rect, w: f32, c: Color) {
        unsafe { self.ctx.DrawRectangle(&r.d2d(), self.brush(c), w, &self.dash) }
    }

    pub fn fill_rrect(&self, r: Rect, rad: f32, c: Color) {
        let rr = D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: rad, radiusY: rad };
        unsafe { self.ctx.FillRoundedRectangle(&rr, self.brush(c)) }
    }

    pub fn stroke_rrect(&self, r: Rect, rad: f32, w: f32, c: Color) {
        let rr = D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: rad, radiusY: rad };
        unsafe { self.ctx.DrawRoundedRectangle(&rr, self.brush(c), w, None) }
    }

    pub fn fill_circle(&self, p: Pt, rad: f32, c: Color) {
        let e = D2D1_ELLIPSE { point: p.v(), radiusX: rad, radiusY: rad };
        unsafe { self.ctx.FillEllipse(&e, self.brush(c)) }
    }

    pub fn stroke_circle(&self, p: Pt, rad: f32, w: f32, c: Color) {
        let e = D2D1_ELLIPSE { point: p.v(), radiusX: rad, radiusY: rad };
        unsafe { self.ctx.DrawEllipse(&e, self.brush(c), w, None) }
    }

    pub fn line(&self, a: Pt, b: Pt, w: f32, c: Color) {
        unsafe { self.ctx.DrawLine(a.v(), b.v(), self.brush(c), w, &self.round) }
    }

    pub fn fill_geom(&self, g: &ID2D1Geometry, c: Color) {
        unsafe { self.ctx.FillGeometry(g, self.brush(c), None) }
    }

    pub fn stroke_geom(&self, g: &ID2D1Geometry, w: f32, c: Color) {
        unsafe { self.ctx.DrawGeometry(g, self.brush(c), w, &self.round) }
    }

    /// Cheap soft shadow: stacked translucent rounded rects approximating a blur.
    pub fn shadow(&self, r: Rect, rad: f32, spread: f32, alpha: f32, dy: f32) {
        let steps = 7;
        for i in 0..steps {
            let t = (i + 1) as f32 / steps as f32;
            let grow = spread * t;
            let a = alpha * (1.0 - t).powf(1.6) / steps as f32 * 2.2;
            self.fill_rrect(r.offset(0.0, dy).inflate(grow), rad + grow, Color::hexa(0x000000, a));
        }
    }

    /// Floating dark panel used by toolbar, popover, labels and toast.
    pub fn panel(&self, r: Rect, rad: f32, s: f32) {
        self.shadow(r, rad, 14.0 * s, 0.30, 3.0 * s);
        self.fill_rrect(r, rad, crate::theme::PANEL);
        self.stroke_rrect(r.inflate(-0.5), rad - 0.5, 1.0, crate::theme::PANEL_BORDER);
    }

    pub fn icon(&self, icon: Icon, center: Pt, size: f32, c: Color) {
        self.icons.draw(self, icon, center, size, c);
    }

    pub fn push_clip(&self, r: Rect) {
        unsafe { self.ctx.PushAxisAlignedClip(&r.d2d(), D2D1_ANTIALIAS_MODE_ALIASED) }
    }

    pub fn pop_clip(&self) {
        unsafe { self.ctx.PopAxisAlignedClip() }
    }

    pub fn push_opacity(&self, opacity: f32) {
        unsafe {
            let p = D2D1_LAYER_PARAMETERS1 {
                contentBounds: D2D_RECT_F { left: -1e7, top: -1e7, right: 1e7, bottom: 1e7 },
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: Matrix3x2::identity(),
                opacity,
                layerOptions: D2D1_LAYER_OPTIONS1_NONE,
                ..Default::default()
            };
            self.ctx.PushLayer(&p, None);
        }
    }

    pub fn pop_layer(&self) {
        unsafe { self.ctx.PopLayer() }
    }

    // ---------------------------------------------------------------- text

    pub fn format(&self, size: f32, weight: DWRITE_FONT_WEIGHT, display: bool) -> IDWriteTextFormat {
        let key = ((size * 8.0).round() as u32, weight.0, display);
        if let Some(f) = self.formats.borrow().get(&key) {
            return f.clone();
        }
        let family = if display { &self.display_font } else { &self.ui_font };
        let f = unsafe {
            self.dwrite
                .CreateTextFormat(
                    PCWSTR(family.as_ptr()),
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    windows::core::w!("en-us"),
                )
                .expect("CreateTextFormat")
        };
        unsafe {
            let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        }
        self.formats.borrow_mut().insert(key, f.clone());
        f
    }

    pub fn layout(&self, s: &str, size: f32, weight: DWRITE_FONT_WEIGHT, display: bool) -> IDWriteTextLayout {
        let fmt = self.format(size, weight, display);
        unsafe {
            self.dwrite
                .CreateTextLayout(&utf16(s), &fmt, 100_000.0, 100_000.0)
                .expect("CreateTextLayout")
        }
    }

    /// Width/height of a single line of text.
    pub fn measure(&self, s: &str, size: f32, weight: DWRITE_FONT_WEIGHT) -> (f32, f32) {
        let l = self.layout(s, size, weight, false);
        layout_size(&l)
    }

    /// Draws a single line of text vertically centered in `r`.
    pub fn text(&self, s: &str, r: Rect, size: f32, weight: DWRITE_FONT_WEIGHT, c: Color, align: Align) {
        let l = self.layout(s, size, weight, false);
        let (w, h) = layout_size(&l);
        let x = match align {
            Align::Left => r.x0,
            Align::Center => r.cx() - w * 0.5,
            Align::Right => r.x1 - w,
        };
        let y = r.cy() - h * 0.5;
        self.draw_layout(&l, Pt::new(x.round(), y.round()), c);
    }

    pub fn draw_layout(&self, l: &IDWriteTextLayout, origin: Pt, c: Color) {
        unsafe {
            self.ctx
                .DrawTextLayout(origin.v(), l, self.brush(c), D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT)
        }
    }

    // ---------------------------------------------------------------- geometry

    pub fn path(&self, build: impl FnOnce(&ID2D1GeometrySink)) -> Result<ID2D1Geometry> {
        unsafe {
            let g = self.factory.CreatePathGeometry()?;
            let sink = g.Open()?;
            build(&sink);
            sink.Close()?;
            g.cast()
        }
    }
}

pub fn layout_size(l: &IDWriteTextLayout) -> (f32, f32) {
    let mut m = DWRITE_TEXT_METRICS::default();
    unsafe {
        let _ = l.GetMetrics(&mut m);
    }
    (m.widthIncludingTrailingWhitespace, m.height)
}

fn pick_font(dwrite: &IDWriteFactory, candidates: &[&str]) -> Vec<u16> {
    unsafe {
        let mut coll: Option<IDWriteFontCollection> = None;
        if dwrite.GetSystemFontCollection(&mut coll, false).is_ok() {
            if let Some(coll) = coll {
                for c in candidates {
                    let name = wide(c);
                    let mut idx = 0u32;
                    let mut exists = windows::core::BOOL(0);
                    if coll.FindFamilyName(PCWSTR(name.as_ptr()), &mut idx, &mut exists).is_ok() && exists.as_bool() {
                        return name;
                    }
                }
            }
        }
    }
    wide(candidates.last().copied().unwrap_or("Segoe UI"))
}

fn create_d3d_device() -> Result<ID3D11Device> {
    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
        D3D_FEATURE_LEVEL_9_3,
    ];
    let mut last_err = None;
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut dev = None;
        let r = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                None,
            )
        };
        match r {
            Ok(()) => {
                if let Some(d) = dev {
                    return Ok(d);
                }
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL)))
}

/// A composition swap chain bound to one window.
pub struct Surface {
    swapchain: IDXGISwapChain1,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
    bitmap: Option<ID2D1Bitmap1>,
    pub w: u32,
    pub h: u32,
}

impl Surface {
    pub fn new(g: &Gfx, hwnd: HWND, w: u32, h: u32) -> Result<Surface> {
        unsafe {
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w.max(1),
                Height: h.max(1),
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };
            let swapchain = g.dxgi_factory.CreateSwapChainForComposition(&g.d3d, &desc, None)?;
            let target = g.dcomp.CreateTargetForHwnd(hwnd, true)?;
            let visual = g.dcomp.CreateVisual()?;
            visual.SetContent(&swapchain)?;
            target.SetRoot(&visual)?;
            g.dcomp.Commit()?;
            Ok(Surface { swapchain, _target: target, _visual: visual, bitmap: None, w: w.max(1), h: h.max(1) })
        }
    }

    pub fn resize(&mut self, g: &Gfx, w: u32, h: u32) -> Result<()> {
        let (w, h) = (w.max(1), h.max(1));
        if w == self.w && h == self.h {
            return Ok(());
        }
        self.bitmap = None;
        unsafe {
            g.ctx.SetTarget(None::<&ID2D1Image>);
            self.swapchain.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
        }
        self.w = w;
        self.h = h;
        Ok(())
    }

    /// Binds the back buffer as the D2D target and starts drawing.
    pub fn begin(&mut self, g: &Gfx) -> Result<()> {
        unsafe {
            if self.bitmap.is_none() {
                let surface: IDXGISurface = self.swapchain.GetBuffer(0)?;
                let props = D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                    ..Default::default()
                };
                self.bitmap = Some(g.ctx.CreateBitmapFromDxgiSurface(&surface, Some(&props))?);
            }
            if let Some(b) = &self.bitmap {
                g.ctx.SetTarget(b);
            }
            g.ctx.BeginDraw();
            g.ctx.SetTransform(&Matrix3x2::identity());
        }
        Ok(())
    }

    pub fn end(&mut self, g: &Gfx) -> Result<()> {
        unsafe {
            let r = g.ctx.EndDraw(None, None);
            g.ctx.SetTarget(None::<&ID2D1Image>);
            r?;
            self.swapchain.Present(1, DXGI_PRESENT(0)).ok()
        }
    }

    /// Presents a fully transparent frame (so a re-shown window never flashes stale content).
    pub fn clear_transparent(&mut self, g: &Gfx) -> Result<()> {
        self.begin(g)?;
        g.clear(Color::hexa(0, 0.0));
        self.end(g)
    }

    /// Shrinks the buffers to almost nothing while the window is hidden, to free VRAM.
    pub fn trim(&mut self, g: &Gfx) {
        let _ = self.resize(g, 8, 8);
        let _ = self.clear_transparent(g);
    }
}
