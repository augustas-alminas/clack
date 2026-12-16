//! Native Windows 11 Fluent Image Editor window (`clack.imgedit`).
//!
//! Opens opt-in from the snip overlay (`Edit` / `Ctrl+E`), the tray ("Edit clipboard image" /
//! "Open image…"), or drag-and-drop. Keeps quick snips single-step while providing a GPU-native
//! canvas for split-axis mirroring, lossless rotate/flip, crop/straighten/canvas-expand, region
//! marquee with floating patches & `Ctrl+V` clipboard paste, resize, eyedropper, and Clack's
//! full live annotation suite.

pub mod model;
mod render;

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::{InvalidateRect, MonitorFromPoint, ValidateRect, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::{Matrix3x2, Vector2};

use crate::annot::{grip_cursor, grips, handle_cursor, reshape, update_shape, Annot, Grip, Handle, Mosaic, Restyle, Shape, Tool};
use crate::clipboard;
use crate::config::UiState;
use crate::gfx::{Gfx, Surface};
use crate::imageio::{ImageBuf, MirrorAxis, MirrorDir, MirrorMode};
use crate::settings::fluent::Theme;
use crate::theme as ov_theme;
use crate::util::{hiword, loword, Color, Pt, Rect};

pub use model::{Format, Model};
use model::{AspectPreset, BgFill, CropState, MirrorState, ModeTool, PatchOp, ResizeField, ResizePopover, Snapshot};
use render::{slider_track, Layout, BOT_H, RAIL_W, TOP_H};

const WINDOW_STYLE: WINDOW_STYLE = WS_OVERLAPPEDWINDOW;
const MIN_W: f32 = 760.0;
const MIN_H: f32 = 540.0;
const TIMER_CARET: usize = 1;
const TIMER_TOOLTIP: usize = 2;
const TIMER_DISCARD: usize = 3;
const TOOLTIP_DELAY: f32 = 0.45;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub(super) enum Btn {
    AnnotTool(Tool),
    Eyedropper,
    Style,
    Swatch(usize),
    Size(usize),
    Crop,
    Mirror,
    Region,
    RotCcw,
    RotCw,
    FlipH,
    FlipV,
    /// Opens the resize popover (from the dimension pill).
    Resize,
    /// Rotate / flip the Region selection (pill buttons); the rail ones always act on the image.
    Patch(PatchOp),
    /// Which side is mirrored onto which: the axis and the direction in one choice.
    MirrorSide(MirrorAxis, MirrorDir),
    MirrorMode(MirrorMode),
    CropAspect(AspectPreset),
    CropFill(BgFill),
    CropAngle,
    CropReset,
    RegionDup,
    RegionClear,
    ModeCancel,
    ModeApply,
    ResizeW,
    ResizeH,
    ResizeLock,
    ResizePct(u32),
    ResizeApply,
    DimPill,
    ZoomOut,
    ZoomReset,
    ZoomIn,
    ZoomFit,
    Undo,
    Redo,
    FmtPng,
    FmtJpg,
    Discard,
    Save,
    Copy,
    DlgDiscard,
    DlgKeep,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub(super) enum Popover {
    None,
    Style,
    Resize,
}

pub(super) struct TextEdit {
    pub annot: Annot,
    pub caret: usize,
    pub before: Option<(Vec<Annot>, u64)>,
}

impl TextEdit {
    pub fn text(&self) -> &str {
        match &self.annot.shape {
            Shape::Text { text, .. } => text,
            _ => "",
        }
    }
    fn text_mut(&mut self) -> &mut String {
        self.annot.invalidate();
        match &mut self.annot.shape {
            Shape::Text { text, .. } => text,
            _ => unreachable!(),
        }
    }
}

pub(super) enum Drag {
    None,
    Button(Btn),
    Pan { start: Pt, orig: Pt },
    Draw,
    MoveAnnot { index: Option<usize>, start: Pt, shift: Pt, moved: bool, before: Vec<Annot> },
    Reshape { index: usize, grip: Grip, start: Pt, orig: Shape, moved: bool, before: Vec<Annot> },
    MirrorAxis { start: Pt, orig_pos: i32, moved: bool },
    CropHandle { handle: Handle, start: Pt, orig: Rect },
    CropMove { start: Pt, orig: Rect },
    CropAngle,
    RegionSelect { start: Pt },
    PatchMove { start: Pt, orig: Rect },
    PatchResize { handle: Handle, start: Pt, orig: Rect },
}

/// What the app should do after an image editor event.
pub enum ImgEditorAction {
    None,
    /// User closed / discarded this editor window.
    Discard,
    /// Export the composited image to file (and optionally clipboard).
    Export {
        pbgra: Vec<u8>,
        w: u32,
        h: u32,
        format: Format,
        copy: bool,
        anchor: Rect,
        scale: f32,
    },
    /// User dropped an image file onto a dirty editor; open it in a fresh window.
    OpenFile(PathBuf),
}

pub struct ImageEditor {
    hwnd: HWND,
    surface: Option<Surface>,
    theme: Theme,
    mica: bool,
    dpi: u32,
    size: (u32, u32),
    pub model: Model,
    gpu_img: Option<(u64, ID2D1Bitmap1)>,
    gpu_patch: Option<(u64, ID2D1Bitmap1)>,
    /// Pre-composited image + annotations bitmap used during live Mirror / Crop GPU preview.
    preview_bmp: Option<ID2D1Bitmap1>,
    mosaic: Option<(u64, Mosaic)>,
    current: Option<Annot>,
    text: Option<TextEdit>,
    hover_annot: Option<usize>,
    hover: Option<Btn>,
    hover_since: Instant,
    pressed: Option<Btn>,
    popover: Popover,
    drag: Drag,
    mouse: Pt,
    space_down: bool,
    tracking: bool,
    caret_on: bool,
    discard_armed: bool,
    confirm: bool,
    icons: Option<(HICON, HICON)>,
    drawn: Option<u64>,
    /// Zoom Crop or Mirror fitted the view to when it opened from a fitted view; leaving the
    /// mode fits again unless the zoom was changed in between.
    mode_zoom: Option<f32>,
    #[cfg(feature = "devtools")]
    pub timing: (bool, f64, f64),
}

pub fn create_window(class: PCWSTR, hinst: HINSTANCE) -> Result<HWND> {
    unsafe {
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            class,
            w!("Clack Image Editor"),
            WINDOW_STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            960,
            720,
            None,
            None,
            Some(hinst),
            None,
        )
    }
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

impl ImageEditor {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        g: &Gfx,
        hwnd: HWND,
        image: ImageBuf,
        annots: Vec<Annot>,
        work: Rect,
        ui: &UiState,
        unsaved_snip: bool,
        title: Option<&str>,
    ) -> Result<ImageEditor> {
        let mut ed = ImageEditor::new(g, hwnd, image, annots, ui, unsaved_snip)?;
        ed.apply_window_theme();
        ed.place(work);
        ed.set_icons();
        ed.set_title(title);
        unsafe {
            DragAcceptFiles(hwnd, true);
        }
        ed.on_size(g);
        ed.fit_initial(g);
        ed.render(g);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            crate::overlay::force_foreground(hwnd);
        }
        Ok(ed)
    }

    fn new(g: &Gfx, hwnd: HWND, image: ImageBuf, annots: Vec<Annot>, ui: &UiState, unsaved_snip: bool) -> Result<ImageEditor> {
        let surface = if hwnd.is_invalid() { None } else { Some(Surface::new(g, hwnd, 8, 8)?) };
        let dpi = if hwnd.is_invalid() { 96 } else { unsafe { GetDpiForWindow(hwnd) }.max(96) };
        Ok(ImageEditor {
            hwnd,
            surface,
            theme: Theme::system(),
            mica: false,
            dpi,
            size: (960, 720),
            model: Model::new(image, annots, ui, unsaved_snip),
            gpu_img: None,
            gpu_patch: None,
            preview_bmp: None,
            mosaic: None,
            current: None,
            text: None,
            hover_annot: None,
            hover: None,
            hover_since: Instant::now(),
            pressed: None,
            popover: Popover::None,
            drag: Drag::None,
            mouse: Pt::default(),
            space_down: false,
            tracking: false,
            caret_on: true,
            discard_armed: false,
            confirm: false,
            icons: None,
            drawn: None,
            mode_zoom: None,
            #[cfg(feature = "devtools")]
            timing: (false, 0.0, 0.0),
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub(super) fn s(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    pub fn store_prefs(&self, ui: &mut UiState) {
        self.model.store_prefs(ui);
    }

    pub fn toast_anchor(&self) -> (Rect, f32) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut rc);
        }
        let s = self.s();
        let cx = (rc.left + rc.right) as f32 * 0.5;
        let y = rc.bottom as f32 - 80.0 * s;
        (Rect::new(cx, y, cx, y), s)
    }

    pub fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    pub fn show_again(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            crate::overlay::force_foreground(self.hwnd);
        }
    }

    pub fn reset_device(&mut self, g: &Gfx) {
        self.surface = Surface::new(g, self.hwnd, 8, 8).ok();
        self.size = (8, 8);
        self.gpu_img = None;
        self.gpu_patch = None;
        self.preview_bmp = None;
        self.mosaic = None;
        self.on_size(g);
    }

    pub fn destroy(&mut self) {
        self.surface = None;
        self.gpu_img = None;
        self.gpu_patch = None;
        self.preview_bmp = None;
        self.mosaic = None;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_CARET);
            let _ = KillTimer(Some(self.hwnd), TIMER_TOOLTIP);
            let _ = KillTimer(Some(self.hwnd), TIMER_DISCARD);
            let _ = DestroyWindow(self.hwnd);
            if let Some((a, b)) = self.icons.take() {
                let _ = DestroyIcon(a);
                let _ = DestroyIcon(b);
            }
        }
    }

    // ------------------------------------------------------------------ window setup

    fn apply_window_theme(&mut self) {
        unsafe {
            let dark: windows::core::BOOL = self.theme.dark.into();
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const _ as *const _,
                std::mem::size_of::<windows::core::BOOL>() as u32,
            );
            let backdrop = DWMSBT_MAINWINDOW;
            self.mica = std::env::var_os("CLACK_NO_MICA").is_none()
                && DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_SYSTEMBACKDROP_TYPE,
                    &backdrop as *const _ as *const _,
                    std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
                )
                .is_ok();
            if self.mica {
                let m = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
                let _ = DwmExtendFrameIntoClientArea(self.hwnd, &m);
            }
        }
    }

    fn set_icons(&mut self) {
        let s = self.s();
        let small = crate::tray::make_icon((16.0 * s).round() as u32);
        let big = crate::tray::make_icon((32.0 * s).round() as u32);
        unsafe {
            SendMessageW(self.hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(small.0 as isize)));
            SendMessageW(self.hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(big.0 as isize)));
            if let Some((a, b)) = self.icons.replace((small, big)) {
                let _ = DestroyIcon(a);
                let _ = DestroyIcon(b);
            }
        }
    }

    fn set_title(&self, custom: Option<&str>) {
        let title = match custom {
            Some(t) => format!("{t} — Clack"),
            None => format!("Image Editor · {} × {}", self.model.w(), self.model.h()),
        };
        let w = crate::util::wide(&title);
        unsafe {
            let _ = SetWindowTextW(self.hwnd, PCWSTR(w.as_ptr()));
        }
    }

    fn place(&mut self, work: Rect) {
        unsafe {
            let mon = MonitorFromPoint(POINT { x: work.cx() as i32, y: work.cy() as i32 }, MONITOR_DEFAULTTONEAREST);
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            self.dpi = dx.max(96);
        }
        let s = self.s();
        // Leave enough margin around the image so normal snips open at crisp 100% (1:1 pixels).
        let chrome_w = (RAIL_W + 96.0) * s;
        let chrome_h = (TOP_H + BOT_H + 96.0) * s;
        let cw = (self.model.w() as f32 + chrome_w).clamp(MIN_W * s, work.w() * 0.88).round();
        let ch = (self.model.h() as f32 + chrome_h).clamp(MIN_H * s, work.h() * 0.88).round();
        let mut rc = RECT { left: 0, top: 0, right: cw as i32, bottom: ch as i32 };
        unsafe {
            let _ = AdjustWindowRectExForDpi(&mut rc, WINDOW_STYLE, false, WINDOW_EX_STYLE(0), self.dpi);
            let (ww, wh) = (rc.right - rc.left, rc.bottom - rc.top);
            let x = work.x0 as i32 + (work.w() as i32 - ww) / 2;
            let y = work.y0 as i32 + (work.h() as i32 - wh) / 2;
            let _ = SetWindowPos(self.hwnd, None, x, y.max(work.y0 as i32), ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
            self.dpi = GetDpiForWindow(self.hwnd).max(96);
        }
    }

    fn on_size(&mut self, g: &Gfx) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let (w, h) = ((rc.right - rc.left).max(1) as u32, (rc.bottom - rc.top).max(1) as u32);
        self.size = (w, h);
        if let Some(sf) = &mut self.surface {
            let _ = sf.resize(g, w, h);
        }
        if self.model.camera.fit_mode {
            let l = self.layout(g);
            self.model.camera.fit(l.well, self.model.w(), self.model.h(), 24.0 * self.s(), true);
        }
        self.drawn = None;
    }

    fn fit_initial(&mut self, g: &Gfx) {
        let l = self.layout(g);
        let pad = if self.model.crop.is_some() || self.model.mirror.is_some() { 64.0 * self.s() } else { 32.0 * self.s() };
        self.model.camera.fit(l.well, self.model.w(), self.model.h(), pad, true);
    }

    fn invalidate(&self) {
        if !self.hwnd.is_invalid() {
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
    }

    // ------------------------------------------------------------------ GPU sync & baking

    fn sync_gpu(&mut self, g: &Gfx) {
        let ver = self.model.image_version;
        if self.gpu_img.as_ref().is_none_or(|(v, _)| *v != ver) {
            let img = &self.model.image;
            if let Ok(bmp) = g.bitmap_pbgra(img.w, img.h, &img.pixels, img.w * 4) {
                self.gpu_img = Some((ver, bmp));
            }
            self.mosaic = None;
        }
        if let Some(p) = &self.model.region.patch {
            if self.gpu_patch.as_ref().is_none_or(|(v, _)| *v != p.version) {
                if let Ok(bmp) = g.bitmap_pbgra(p.pixels.w, p.pixels.h, &p.pixels.pixels, p.pixels.w * 4) {
                    self.gpu_patch = Some((p.version, bmp));
                }
            }
        } else {
            self.gpu_patch = None;
        }
        let needs_mosaic = self.model.annots.iter().any(|a| matches!(a.shape, Shape::Pixelate(..)))
            || self.current.as_ref().is_some_and(|a| matches!(a.shape, Shape::Pixelate(..)));
        if needs_mosaic && self.mosaic.as_ref().is_none_or(|(v, _)| *v != ver) {
            if let Some((_, bmp)) = &self.gpu_img {
                let block = (11.0 * self.s()).round().max(6.0) as u32;
                if let Ok(m) = g.mosaic_from_bitmap(bmp, self.model.w(), self.model.h(), block) {
                    self.mosaic = Some((ver, Mosaic { bitmap: m, block: block as f32 }));
                }
            }
        }
    }

    /// Renders `model.image` + all live annotations into a single `PBGRA` `ImageBuf`.
    /// Zero GPU work when there are no annotations!
    fn bake_composite(&mut self, g: &Gfx) -> Result<ImageBuf> {
        self.sync_gpu(g);
        if self.model.annots.is_empty() {
            return Ok((*self.model.image).clone());
        }
        let (w, h) = (self.model.w(), self.model.h());
        let bmp = self.gpu_img.as_ref().map(|(_, b)| b.clone());
        let mosaic = self.mosaic.as_ref().map(|(_, m)| m);
        let px = g.render_offscreen(w, h, || unsafe {
            if let Some(bmp) = &bmp {
                let r = D2D_RECT_F { left: 0.0, top: 0.0, right: w as f32, bottom: h as f32 };
                g.ctx.DrawBitmap(bmp, Some(&r), 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, Some(&r), None);
            }
            g.push_clip(Rect::xywh(0.0, 0.0, w as f32, h as f32));
            for a in &self.model.annots {
                a.draw(g, mosaic);
            }
            g.pop_clip();
        })?;
        Ok(ImageBuf::from_pbgra(w, h, px))
    }

    /// Pre-bakes a GPU bitmap of `image + annots` ONCE when entering Mirror or Crop mode so
    /// dragging the mirror axis or straighten angle renders at 120+ fps with zero per-frame work.
    fn prepare_mode_preview(&mut self, g: &Gfx) {
        self.sync_gpu(g);
        if self.model.annots.is_empty() {
            self.preview_bmp = None;
            return;
        }
        if let Ok(baked) = self.bake_composite(g) {
            self.preview_bmp = g.bitmap_pbgra(baked.w, baked.h, &baked.pixels, baked.w * 4).ok();
        }
    }

    fn bake_crop_straighten(&mut self, g: &Gfx, c: &CropState) -> Result<ImageBuf> {
        self.sync_gpu(g);
        let r = c.rect.round();
        let (ow, oh) = c.out_size();
        let (iw, ih) = (self.model.w() as f32, self.model.h() as f32);
        let bmp = if let Some(b) = &self.preview_bmp {
            Some(b.clone())
        } else {
            let baked = self.bake_composite(g)?;
            g.bitmap_pbgra(baked.w, baked.h, &baked.pixels, baked.w * 4).ok()
        };
        let fill = c.fill.color();
        let angle = c.angle_deg;
        let px = g.render_offscreen(ow, oh, || unsafe {
            if fill.a > 0.0 {
                g.clear(fill);
            }
            if let Some(bmp) = &bmp {
                let rot = Matrix3x2::rotation_around(angle, Vector2 { X: iw * 0.5, Y: ih * 0.5 });
                let trans = Matrix3x2::translation(-r.x0, -r.y0);
                g.ctx.SetTransform(&(rot * trans));
                let sr = D2D_RECT_F { left: 0.0, top: 0.0, right: iw, bottom: ih };
                g.ctx.DrawBitmap(bmp, Some(&sr), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, Some(&sr), None);
            }
        })?;
        Ok(ImageBuf::from_pbgra(ow, oh, px))
    }

    fn bake_resize(&mut self, g: &Gfx, nw: u32, nh: u32) -> Result<ImageBuf> {
        self.sync_gpu(g);
        let (iw, ih) = (self.model.w() as f32, self.model.h() as f32);
        let Some((_, bmp)) = &self.gpu_img else {
            return Ok(self.model.image.resize_bilinear(nw, nh));
        };
        let bmp = bmp.clone();
        let px = g.render_offscreen(nw, nh, || unsafe {
            let dst = D2D_RECT_F { left: 0.0, top: 0.0, right: nw as f32, bottom: nh as f32 };
            let src = D2D_RECT_F { left: 0.0, top: 0.0, right: iw, bottom: ih };
            g.ctx.DrawBitmap(&bmp, Some(&dst), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, Some(&src), None);
        })?;
        Ok(ImageBuf::from_pbgra(nw, nh, px))
    }

    pub(super) fn canvas_interp(&self, zoom: f32) -> D2D1_INTERPOLATION_MODE {
        if zoom >= 1.95 || (zoom - 1.0).abs() < 0.005 {
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        } else if !matches!(self.drag, Drag::None) {
            D2D1_INTERPOLATION_MODE_LINEAR
        } else {
            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC
        }
    }

    pub(super) fn tooltip_on(&self) -> bool {
        self.hover.is_some() && self.pressed.is_none() && self.hover_since.elapsed().as_secs_f32() > TOOLTIP_DELAY
    }

    pub(in crate::imgedit) fn over_floating(&self, l: &Layout, p: Pt) -> bool {
        l.pill.is_some_and(|r| r.contains(p)) || l.popover.is_some_and(|r| r.contains(p))
    }

    // ------------------------------------------------------------------ rendering

    fn frame_key(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.size.hash(&mut h);
        self.dpi.hash(&mut h);
        self.theme.dark.hash(&mut h);
        self.model.image_version.hash(&mut h);
        self.model.annot_version.hash(&mut h);
        self.model.tool.hash(&mut h);
        self.model.format.hash(&mut h);
        self.model.palette_idx.hash(&mut h);
        self.model.color.r.to_bits().hash(&mut h);
        self.model.color.g.to_bits().hash(&mut h);
        self.model.color.b.to_bits().hash(&mut h);
        self.model.size.hash(&mut h);
        self.model.selected.hash(&mut h);
        self.model.can_undo().hash(&mut h);
        self.model.can_redo().hash(&mut h);
        self.model.camera.zoom.to_bits().hash(&mut h);
        self.model.camera.pan.x.to_bits().hash(&mut h);
        self.model.camera.pan.y.to_bits().hash(&mut h);
        self.hover.hash(&mut h);
        self.pressed.hash(&mut h);
        self.popover.hash(&mut h);
        self.hover_annot.hash(&mut h);
        self.caret_on.hash(&mut h);
        self.discard_armed.hash(&mut h);
        self.confirm.hash(&mut h);
        self.tooltip_on().hash(&mut h);
        if let Some(a) = &self.current {
            a.summary().hash(&mut h);
        }
        if let Some(t) = &self.text {
            t.text().hash(&mut h);
            t.caret.hash(&mut h);
            t.annot.summary().hash(&mut h);
        }
        if let Some(m) = &self.model.mirror {
            (m.axis, m.pos, m.dir, m.mode, m.snapped).hash(&mut h);
        }
        if let Some(c) = &self.model.crop {
            (c.rect.x0.to_bits(), c.rect.y0.to_bits(), c.rect.x1.to_bits(), c.rect.y1.to_bits(), c.angle_deg.to_bits(), c.aspect, c.fill).hash(&mut h);
        }
        if let Some(r) = self.model.region.rect {
            (r.x0.to_bits(), r.y0.to_bits(), r.x1.to_bits(), r.y1.to_bits()).hash(&mut h);
        }
        if let Some(p) = &self.model.region.patch {
            (p.version, p.rect.x0.to_bits(), p.rect.y0.to_bits(), p.rect.x1.to_bits(), p.rect.y1.to_bits()).hash(&mut h);
        }
        if let Some(rp) = &self.model.resize {
            (rp.w_box.text(), rp.w_box.caret, rp.h_box.text(), rp.h_box.caret, rp.lock_aspect, rp.focused as u8).hash(&mut h);
        }
        if self.model.tool == ModeTool::Eyedropper || matches!(self.drag, Drag::RegionSelect { .. }) {
            (self.mouse.x as i32, self.mouse.y as i32).hash(&mut h);
        }
        h.finish()
    }

    fn render(&mut self, g: &Gfx) {
        self.sync_gpu(g);
        let key = self.frame_key();
        if self.drawn == Some(key) {
            #[cfg(feature = "devtools")]
            {
                self.timing = (false, 0.0, 0.0);
            }
            return;
        }
        let l = self.layout(g);
        let Some(mut sf) = self.surface.take() else { return };
        let t0 = Instant::now();
        if sf.begin(g).is_ok() {
            self.draw(g, &l);
            let t1 = Instant::now();
            if sf.end(g).is_ok() {
                self.drawn = Some(key);
                #[cfg(feature = "devtools")]
                {
                    self.timing = (true, (t1 - t0).as_secs_f64() * 1000.0, t1.elapsed().as_secs_f64() * 1000.0);
                }
            }
            let _ = (t0, t1);
        }
        self.surface = Some(sf);
    }

    // ------------------------------------------------------------------ Win32 message dispatch

    pub fn handle(&mut self, g: &Gfx, msg: u32, wp: WPARAM, lp: LPARAM) -> (Option<LRESULT>, ImgEditorAction) {
        let mut action = ImgEditorAction::None;
        let res = match msg {
            WM_PAINT => {
                unsafe {
                    let _ = ValidateRect(Some(self.hwnd), None);
                }
                self.render(g);
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_SIZE => {
                self.on_size(g);
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_GETMINMAXINFO => {
                let mmi = unsafe { &mut *(lp.0 as *mut MINMAXINFO) };
                let s = self.s();
                let mut rc = RECT { left: 0, top: 0, right: (MIN_W * s).round() as i32, bottom: (MIN_H * s).round() as i32 };
                unsafe {
                    let _ = AdjustWindowRectExForDpi(&mut rc, WINDOW_STYLE, false, WINDOW_EX_STYLE(0), self.dpi);
                }
                mmi.ptMinTrackSize = POINT { x: rc.right - rc.left, y: rc.bottom - rc.top };
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                self.dpi = (wp.0 & 0xFFFF).max(96) as u32;
                let r = unsafe { &*(lp.0 as *const RECT) };
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                self.set_icons();
                self.on_size(g);
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_SETTINGCHANGE => {
                let next = Theme::system();
                if next != self.theme {
                    self.theme = next;
                    self.apply_window_theme();
                    self.drawn = None;
                    self.invalidate();
                }
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                action = self.request_close();
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                if !self.tracking {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    self.tracking = true;
                }
                let p = Pt::new(loword(lp.0) as f32, hiword(lp.0) as f32);
                self.on_move(g, p);
                self.set_cursor(g);
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                self.hover = None;
                self.hover_annot = None;
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let p = Pt::new(loword(lp.0) as f32, hiword(lp.0) as f32);
                action = self.on_down(g, p, msg == WM_LBUTTONDBLCLK);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let p = Pt::new(loword(lp.0) as f32, hiword(lp.0) as f32);
                action = self.on_up(g, p);
                Some(LRESULT(0))
            }
            WM_MBUTTONDOWN => {
                let p = Pt::new(loword(lp.0) as f32, hiword(lp.0) as f32);
                self.mouse = p;
                self.drag = Drag::Pan { start: p, orig: self.model.camera.pan };
                self.capture_mouse();
                self.set_cursor(g);
                Some(LRESULT(0))
            }
            WM_MBUTTONUP => {
                if matches!(self.drag, Drag::Pan { .. }) {
                    self.drag = Drag::None;
                    self.release_mouse();
                    self.invalidate();
                }
                Some(LRESULT(0))
            }
            WM_RBUTTONDOWN => {
                self.on_right();
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = hiword(wp.0 as isize);
                let mut pt = POINT { x: loword(lp.0), y: hiword(lp.0) };
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::ScreenToClient(self.hwnd, &mut pt);
                }
                self.on_wheel(g, delta, Pt::new(pt.x as f32, pt.y as f32));
                Some(LRESULT(0))
            }
            // Alt keys the editor owns (rotate / flip); every other one goes to DefWindowProc so
            // Alt+F4 closes and Alt+Space opens the window menu.
            WM_SYSKEYDOWN if !matches!(VIRTUAL_KEY(wp.0 as u16), VK_LEFT | VK_RIGHT | VK_H | VK_V) => None,
            // Alt+H / Alt+V have no menu mnemonic to match: without this DefWindowProc beeps.
            WM_SYSCHAR if matches!(char::from_u32(wp.0 as u32), Some('h' | 'H' | 'v' | 'V')) => Some(LRESULT(0)),
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = VIRTUAL_KEY(wp.0 as u16);
                if msg == WM_KEYDOWN && vk == VK_SPACE && self.text.is_none() && self.popover != Popover::Resize {
                    self.space_down = true;
                    self.set_cursor(g);
                    return (Some(LRESULT(0)), ImgEditorAction::None);
                }
                action = self.on_key(g, vk);
                Some(LRESULT(0))
            }
            WM_KEYUP | WM_SYSKEYUP => {
                if VIRTUAL_KEY(wp.0 as u16) == VK_SPACE {
                    self.space_down = false;
                    self.set_cursor(g);
                }
                Some(LRESULT(0))
            }
            WM_CHAR => {
                self.on_char(wp.0 as u32);
                Some(LRESULT(0))
            }
            WM_SETCURSOR => {
                if loword(lp.0) as u32 == HTCLIENT {
                    self.set_cursor(g);
                    Some(LRESULT(1))
                } else {
                    None
                }
            }
            WM_CAPTURECHANGED => {
                if !matches!(self.drag, Drag::None) && unsafe { GetCapture() } != self.hwnd {
                    self.cancel_drag();
                }
                Some(LRESULT(0))
            }
            WM_DROPFILES => {
                let hdrop = HDROP(wp.0 as *mut _);
                action = self.on_drop_files(g, hdrop);
                unsafe {
                    DragFinish(hdrop);
                }
                Some(LRESULT(0))
            }
            WM_TIMER => {
                match wp.0 {
                    TIMER_CARET => {
                        self.caret_on = !self.caret_on;
                        if self.text.is_none() && self.popover != Popover::Resize {
                            unsafe {
                                let _ = KillTimer(Some(self.hwnd), TIMER_CARET);
                            }
                        }
                    }
                    TIMER_TOOLTIP => unsafe {
                        let _ = KillTimer(Some(self.hwnd), TIMER_TOOLTIP);
                    },
                    TIMER_DISCARD => {
                        self.discard_armed = false;
                        unsafe {
                            let _ = KillTimer(Some(self.hwnd), TIMER_DISCARD);
                        }
                    }
                    _ => {}
                }
                self.invalidate();
                Some(LRESULT(0))
            }
            _ => None,
        };
        (res, action)
    }

    fn capture_mouse(&self) {
        if !self.hwnd.is_invalid() {
            unsafe {
                SetCapture(self.hwnd);
            }
        }
    }

    fn release_mouse(&self) {
        unsafe {
            if GetCapture() == self.hwnd {
                let _ = ReleaseCapture();
            }
        }
    }

    fn start_caret_timer(&mut self) {
        self.caret_on = true;
        if !self.hwnd.is_invalid() {
            unsafe {
                SetTimer(Some(self.hwnd), TIMER_CARET, GetCaretBlinkTime().clamp(300, 1200), None);
            }
        }
    }

    fn request_close(&mut self) -> ImgEditorAction {
        if self.model.dirty {
            self.confirm = true;
            self.invalidate();
            ImgEditorAction::None
        } else {
            ImgEditorAction::Discard
        }
    }

    // ------------------------------------------------------------------ hit testing

    fn button_at(&self, l: &Layout, p: Pt) -> Option<Btn> {
        if let Some((_, discard, keep)) = l.dialog {
            if discard.contains(p) {
                return Some(Btn::DlgDiscard);
            }
            if keep.contains(p) {
                return Some(Btn::DlgKeep);
            }
            return None;
        }
        if let Some(pr) = l.popover {
            if pr.contains(p) {
                return l.pop_items.iter().find(|(_, r)| r.contains(p)).map(|(b, _)| *b);
            }
        }
        if let Some(pr) = l.pill {
            if pr.contains(p) {
                return l.pill_items.iter().find(|(b, r)| r.contains(p) && self.pill_enabled(*b)).map(|(b, _)| *b);
            }
        }
        l.items.iter().find(|(_, r)| r.contains(p)).map(|(b, _)| *b)
    }

    fn box_handle_at(&self, box_screen: Rect, p: Pt) -> Option<Handle> {
        let s = self.s();
        let grab = 10.0 * s;
        let inner = 4.0 * s;
        let corners = [
            (Pt::new(box_screen.x0, box_screen.y0), Handle::NW),
            (Pt::new(box_screen.x1, box_screen.y0), Handle::NE),
            (Pt::new(box_screen.x0, box_screen.y1), Handle::SW),
            (Pt::new(box_screen.x1, box_screen.y1), Handle::SE),
        ];
        for (c, h) in corners {
            if c.dist(p) <= grab {
                return Some(h);
            }
        }
        let in_x = p.x >= box_screen.x0 && p.x <= box_screen.x1;
        let in_y = p.y >= box_screen.y0 && p.y <= box_screen.y1;
        if in_x && p.y >= box_screen.y0 - grab && p.y <= box_screen.y0 + inner {
            return Some(Handle::N);
        }
        if in_x && p.y >= box_screen.y1 - inner && p.y <= box_screen.y1 + grab {
            return Some(Handle::S);
        }
        if in_y && p.x >= box_screen.x0 - grab && p.x <= box_screen.x0 + inner {
            return Some(Handle::W);
        }
        if in_y && p.x >= box_screen.x1 - inner && p.x <= box_screen.x1 + grab {
            return Some(Handle::E);
        }
        None
    }

    fn mirror_axis_hit(&self, well: Rect, p: Pt) -> bool {
        let Some(m) = &self.model.mirror else { return false };
        let (ow, oh) = m.out_size(self.model.w(), self.model.h());
        let out_r = self.model.camera.image_rect(well, ow, oh);
        let zoom = self.model.camera.zoom;
        let tol = 14.0 * self.s();
        match m.axis {
            MirrorAxis::Vertical => {
                let ax = match m.mode {
                    MirrorMode::Replace => out_r.x0 + m.pos as f32 * zoom,
                    MirrorMode::Extend => out_r.cx(),
                };
                (p.x - ax).abs() <= tol && p.y >= out_r.y0 - 20.0 * self.s() && p.y <= out_r.y1 + 20.0 * self.s()
            }
            MirrorAxis::Horizontal => {
                let ay = match m.mode {
                    MirrorMode::Replace => out_r.y0 + m.pos as f32 * zoom,
                    MirrorMode::Extend => out_r.cy(),
                };
                (p.y - ay).abs() <= tol && p.x >= out_r.x0 - 20.0 * self.s() && p.x <= out_r.x1 + 20.0 * self.s()
            }
        }
    }

    fn grip_at(&self, well: Rect, screen_p: Pt) -> Option<(usize, Grip)> {
        let i = self.model.selected.filter(|_| self.model.tool == ModeTool::Annot(Tool::Select) && self.text.is_none())?;
        let a = self.model.annots.get(i)?;
        let reach = 8.0 * self.s();
        grips(a)
            .into_iter()
            .filter_map(|(gr, q)| {
                let sq = self.model.camera.img_to_screen(well, self.model.w(), self.model.h(), q);
                let d = sq.dist(screen_p);
                (d <= reach).then_some((gr, d))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(gr, _)| (i, gr))
    }

    fn grab_annot_at(&self, g: &Gfx, img_p: Pt) -> Option<usize> {
        let zoom = self.model.camera.zoom.max(0.05);
        let tol = 5.0 * self.s() / zoom;
        match self.model.tool {
            ModeTool::Annot(Tool::Text) => self
                .model
                .annots
                .iter()
                .rposition(|a| matches!(a.shape, Shape::Text { .. }) && a.bounds(g).inflate(tol).contains(img_p)),
            ModeTool::Annot(Tool::Select) => self.model.annots.iter().rposition(|a| a.hit(g, img_p, tol)),
            _ => None,
        }
    }

    fn set_cursor(&self, g: &Gfx) {
        let l = self.layout(g);
        let p = self.mouse;
        let id = match &self.drag {
            Drag::Pan { .. } => IDC_SIZEALL,
            Drag::Button(_) => IDC_HAND,
            Drag::CropAngle => IDC_SIZEWE,
            Drag::MirrorAxis { .. } => {
                if self.model.mirror.as_ref().is_some_and(|m| m.axis == MirrorAxis::Horizontal) {
                    IDC_SIZENS
                } else {
                    IDC_SIZEWE
                }
            }
            Drag::CropHandle { handle, .. } | Drag::PatchResize { handle, .. } => handle_cursor(*handle),
            Drag::CropMove { .. } | Drag::PatchMove { .. } | Drag::MoveAnnot { .. } => IDC_SIZEALL,
            Drag::Reshape { grip, .. } => grip_cursor(*grip),
            Drag::Draw | Drag::RegionSelect { .. } => IDC_CROSS,
            Drag::None => {
                if self.space_down && l.well.contains(p) {
                    IDC_SIZEALL
                } else if let Some(b) = self.button_at(&l, p) {
                    if matches!(b, Btn::ResizeW | Btn::ResizeH) {
                        IDC_IBEAM
                    } else {
                        IDC_HAND
                    }
                } else if self.confirm || !l.well.contains(p) || self.over_floating(&l, p) {
                    IDC_ARROW
                } else if let Some(m) = &self.model.mirror {
                    if self.mirror_axis_hit(l.well, p) {
                        if m.axis == MirrorAxis::Vertical { IDC_SIZEWE } else { IDC_SIZENS }
                    } else {
                        IDC_ARROW
                    }
                } else if let Some(c) = &self.model.crop {
                    let cs = self.rect_to_screen(l.well, c.rect);
                    if let Some(h) = self.box_handle_at(cs, p) {
                        handle_cursor(h)
                    } else if cs.contains(p) {
                        IDC_SIZEALL
                    } else {
                        IDC_ARROW
                    }
                } else if self.model.tool == ModeTool::Region {
                    if let Some(patch) = &self.model.region.patch {
                        let ps = self.rect_to_screen(l.well, patch.rect);
                        if let Some(h) = self.box_handle_at(ps, p) {
                            handle_cursor(h)
                        } else if ps.contains(p) {
                            IDC_SIZEALL
                        } else {
                            IDC_CROSS
                        }
                    } else if let Some(r) = self.model.region.rect {
                        let rs = self.rect_to_screen(l.well, r);
                        if rs.contains(p) { IDC_SIZEALL } else { IDC_CROSS }
                    } else {
                        IDC_CROSS
                    }
                } else if let Some((_, grip)) = self.grip_at(l.well, p) {
                    grip_cursor(grip)
                } else if self.hover_annot.is_some() && self.text.is_none() {
                    IDC_SIZEALL
                } else {
                    match self.model.tool {
                        ModeTool::Annot(Tool::Select) => IDC_ARROW,
                        ModeTool::Annot(Tool::Text) => IDC_IBEAM,
                        _ => IDC_CROSS,
                    }
                }
            }
        };
        if let Ok(c) = unsafe { LoadCursorW(None, id) } {
            unsafe {
                SetCursor(Some(c));
            }
        }
    }

    fn rect_to_screen(&self, well: Rect, r: Rect) -> Rect {
        let img_r = self.model.camera.image_rect(well, self.model.w(), self.model.h());
        let z = self.model.camera.zoom;
        Rect::new(img_r.x0 + r.x0 * z, img_r.y0 + r.y0 * z, img_r.x0 + r.x1 * z, img_r.y0 + r.y1 * z)
    }

    // ------------------------------------------------------------------ pointer input

    fn on_move(&mut self, g: &Gfx, p: Pt) {
        self.mouse = p;
        let l = self.layout(g);
        let shift = key_down(VK_SHIFT);
        let alt = key_down(VK_MENU);
        let (iw, ih) = (self.model.w(), self.model.h());
        let s = self.s();
        let img_p = self.model.camera.screen_to_img(l.well, iw, ih, p);
        let zoom = self.model.camera.zoom.max(0.05);

        match &mut self.drag {
            Drag::Pan { start, orig } => {
                self.model.camera.pan = Pt::new(orig.x + (p.x - start.x), orig.y + (p.y - start.y));
                self.model.camera.fit_mode = false;
            }
            Drag::CropAngle => {
                if let (Some(sr), Some(c)) = (l.pill_slider, &mut self.model.crop) {
                    let (x0, x1) = slider_track(sr, s);
                    let frac = ((p.x - x0) / (x1 - x0).max(1.0)).clamp(0.0, 1.0);
                    let mut deg = frac * 90.0 - 45.0;
                    // Sticks at 0° only within the pixel either side of the centre, so small
                    // tilts (what straightening is for) stay reachable.
                    if !alt && deg.abs() < 0.6 {
                        deg = 0.0;
                    }
                    c.set_angle((deg * 10.0).round() / 10.0, iw, ih);
                }
            }
            Drag::MirrorAxis { start, orig_pos, moved } => {
                if !*moved && start.dist(p) >= 3.0 {
                    *moved = true;
                }
                if *moved {
                    if let Some(m) = &self.model.mirror {
                        // The kept side stays put on screen (see `set_mirror_pos`), so in every
                        // mode the axis moves with the pointer.
                        let delta = match m.axis {
                            MirrorAxis::Vertical => (p.x - start.x) / zoom,
                            MirrorAxis::Horizontal => (p.y - start.y) / zoom,
                        };
                        let raw = *orig_pos as f32 + delta;
                        self.set_mirror_pos(raw, 6.0 * s / zoom, !alt);
                    }
                }
            }
            Drag::CropHandle { handle, start, orig } => {
                let d = Pt::new((p.x - start.x) / zoom, (p.y - start.y) / zoom);
                let (h, o) = (*handle, *orig);
                if let Some(c) = &mut self.model.crop {
                    c.resize_from(o, h, d, iw, ih);
                }
            }
            Drag::CropMove { start, orig } => {
                let dx = ((p.x - start.x) / zoom).round();
                let dy = ((p.y - start.y) / zoom).round();
                let o = *orig;
                if let Some(c) = &mut self.model.crop {
                    c.rect = o.offset(dx, dy);
                    c.custom_rect = true;
                }
            }
            Drag::RegionSelect { .. } => {}
            Drag::PatchMove { start, orig } => {
                let dx = (p.x - start.x) / zoom;
                let dy = (p.y - start.y) / zoom;
                let o = *orig;
                self.model.move_patch(o, dx, dy, 6.0 * self.s() / zoom, !alt);
            }
            Drag::PatchResize { handle, start, orig } => {
                let d = Pt::new((p.x - start.x) / zoom, (p.y - start.y) / zoom);
                let (h, o) = (*handle, *orig);
                self.model.resize_patch(o, h, d, shift);
            }
            Drag::Draw => {
                if let Some(a) = &mut self.current {
                    update_shape(&mut a.shape, img_p, shift);
                    a.invalidate();
                }
            }
            Drag::Reshape { index, grip, start, orig, moved, .. } => {
                if !*moved && start.dist(p) >= 2.0 {
                    *moved = true;
                }
                if *moved {
                    let d = Pt::new(((p.x - start.x) / zoom).round(), ((p.y - start.y) / zoom).round());
                    let shape = reshape(orig, *grip, d, shift);
                    if let Some(a) = self.model.annots.get_mut(*index) {
                        a.shape = shape;
                        a.invalidate();
                    }
                    self.model.annot_version += 1;
                }
            }
            Drag::MoveAnnot { index, start, shift: done, moved, .. } => {
                if !*moved && start.dist(p) >= 3.0 {
                    *moved = true;
                }
                if *moved {
                    let want = Pt::new(((p.x - start.x) / zoom).round(), ((p.y - start.y) / zoom).round());
                    let step = want.sub(*done);
                    *done = want;
                    match *index {
                        Some(i) => {
                            if let Some(a) = self.model.annots.get_mut(i) {
                                a.translate(step);
                            }
                        }
                        None => {
                            if let Some(t) = &mut self.text {
                                t.annot.translate(step);
                            }
                        }
                    }
                    self.model.annot_version += 1;
                }
            }
            Drag::Button(_) | Drag::None => {
                let h = self.button_at(&l, p);
                if h != self.hover {
                    self.hover = h;
                    self.hover_since = Instant::now();
                    if h.is_some() && !self.hwnd.is_invalid() {
                        unsafe {
                            SetTimer(Some(self.hwnd), TIMER_TOOLTIP, (TOOLTIP_DELAY * 1000.0) as u32 + 30, None);
                        }
                    }
                }
                let ha = if matches!(self.drag, Drag::None)
                    && self.text.is_none()
                    && !self.confirm
                    && self.popover == Popover::None
                    && l.well.contains(p)
                    && !self.over_floating(&l, p)
                    && matches!(self.model.tool, ModeTool::Annot(Tool::Select | Tool::Text))
                {
                    self.grab_annot_at(g, img_p)
                } else {
                    None
                };
                if ha != self.hover_annot {
                    self.hover_annot = ha;
                }
            }
        }
        self.invalidate();
    }

    fn on_down(&mut self, g: &Gfx, p: Pt, dbl: bool) -> ImgEditorAction {
        self.mouse = p;
        let l = self.layout(g);

        if let Some(b) = self.button_at(&l, p) {
            if b == Btn::CropAngle {
                if dbl {
                    let (w, h) = (self.model.w(), self.model.h());
                    if let Some(c) = &mut self.model.crop {
                        c.set_angle(0.0, w, h);
                    }
                } else {
                    self.drag = Drag::CropAngle;
                    self.capture_mouse();
                    self.on_move(g, p);
                }
                self.invalidate();
                return ImgEditorAction::None;
            }
            self.drag = Drag::Button(b);
            self.pressed = Some(b);
            self.capture_mouse();
            self.invalidate();
            return ImgEditorAction::None;
        }

        if self.confirm {
            return ImgEditorAction::None;
        }

        // Click outside an open popover closes it.
        if self.popover != Popover::None {
            self.popover = Popover::None;
            self.model.resize = None;
            self.invalidate();
            return ImgEditorAction::None;
        }

        if !l.well.contains(p) || self.over_floating(&l, p) {
            return ImgEditorAction::None;
        }

        // Space + Drag pans from any tool.
        if self.space_down {
            self.drag = Drag::Pan { start: p, orig: self.model.camera.pan };
            self.capture_mouse();
            return ImgEditorAction::None;
        }

        // Active Mirror mode: drag the axis line (or click its center grip to flip direction).
        if let Some(m) = &self.model.mirror {
            if self.mirror_axis_hit(l.well, p) {
                self.drag = Drag::MirrorAxis { start: p, orig_pos: m.pos, moved: false };
                self.capture_mouse();
                return ImgEditorAction::None;
            }
            return ImgEditorAction::None;
        }

        // Active Crop mode: grab handles or move crop box.
        if let Some(c) = &self.model.crop {
            let cs = self.rect_to_screen(l.well, c.rect);
            let orig = c.rect;
            if let Some(h) = self.box_handle_at(cs, p) {
                self.drag = Drag::CropHandle { handle: h, start: p, orig };
                self.capture_mouse();
                return ImgEditorAction::None;
            }
            if cs.contains(p) {
                self.drag = Drag::CropMove { start: p, orig };
                self.capture_mouse();
                return ImgEditorAction::None;
            }
            return ImgEditorAction::None;
        }

        let (iw, ih) = (self.model.w(), self.model.h());
        let img_p = self.model.camera.screen_to_img(l.well, iw, ih, p);

        // Eyedropper mode: sample straight pixel from CPU buffer (zero GPU stall!).
        if self.model.tool == ModeTool::Eyedropper {
            let (ix, iy) = (img_p.x.floor() as i32, img_p.y.floor() as i32);
            if ix >= 0 && iy >= 0 && ix < iw as i32 && iy < ih as i32 {
                let (r, gg, b, _) = self.model.image.pixel_straight(ix as u32, iy as u32);
                let col = Color::hex(((r as u32) << 16) | ((gg as u32) << 8) | b as u32);
                self.model.set_custom_color(col);
                if key_down(VK_SHIFT) {
                    clipboard::set_text(self.hwnd, &format!("#{r:02X}{gg:02X}{b:02X}"));
                }
                self.model.tool = self.model.prev_tool;
                self.invalidate();
            }
            return ImgEditorAction::None;
        }

        // Region Marquee mode
        if self.model.tool == ModeTool::Region {
            if let Some(patch) = &self.model.region.patch {
                let ps = self.rect_to_screen(l.well, patch.rect);
                let orig = patch.rect;
                if let Some(h) = self.box_handle_at(ps, p) {
                    self.drag = Drag::PatchResize { handle: h, start: p, orig };
                    self.capture_mouse();
                    return ImgEditorAction::None;
                }
                if ps.contains(p) {
                    self.drag = Drag::PatchMove { start: p, orig };
                    self.capture_mouse();
                    return ImgEditorAction::None;
                }
                // Click outside active patch stamps it cleanly, then starts a fresh marquee.
                self.model.stamp_patch();
                self.sync_gpu(g);
            } else if let Some(sel_r) = self.model.region.rect {
                let rs = self.rect_to_screen(l.well, sel_r);
                if rs.contains(p) && self.model.lift_region(key_down(VK_MENU)) {
                    self.sync_gpu(g);
                    if let Some(patch) = &self.model.region.patch {
                        self.drag = Drag::PatchMove { start: p, orig: patch.rect };
                        self.capture_mouse();
                        self.invalidate();
                        return ImgEditorAction::None;
                    }
                }
            }
            self.model.region.rect = None;
            self.drag = Drag::RegionSelect { start: img_p };
            self.capture_mouse();
            self.invalidate();
            return ImgEditorAction::None;
        }

        // Text editing active: drag text box or commit it.
        if self.text.is_some() {
            let tol = 4.0 * self.s() / self.model.camera.zoom.max(0.05);
            if self.text.as_ref().is_some_and(|t| t.annot.bounds(g).inflate(tol).contains(img_p)) {
                self.drag = Drag::MoveAnnot { index: None, start: p, shift: Pt::default(), moved: false, before: Vec::new() };
                self.capture_mouse();
                return ImgEditorAction::None;
            }
            self.commit_text();
        }

        // Selected annotation grips
        if let Some((index, grip)) = self.grip_at(l.well, p) {
            let orig = self.model.annots[index].shape.clone();
            self.drag = Drag::Reshape { index, grip, start: p, orig, moved: false, before: self.model.annots.clone() };
            self.capture_mouse();
            self.invalidate();
            return ImgEditorAction::None;
        }

        // Grabbing an existing annotation (Select or Text tool)
        if let Some(i) = self.grab_annot_at(g, img_p) {
            if self.model.tool == ModeTool::Annot(Tool::Select) {
                self.select_annot(i);
                if dbl && matches!(self.model.annots[i].shape, Shape::Text { .. }) {
                    self.edit_text(i);
                    self.invalidate();
                    return ImgEditorAction::None;
                }
            }
            self.drag = Drag::MoveAnnot { index: Some(i), start: p, shift: Pt::default(), moved: false, before: self.model.annots.clone() };
            self.capture_mouse();
            self.invalidate();
            return ImgEditorAction::None;
        }

        let ModeTool::Annot(tool) = self.model.tool else {
            return ImgEditorAction::None;
        };
        if tool == Tool::Select {
            self.model.selected = None;
            self.invalidate();
            return ImgEditorAction::None;
        }

        // Start drawing a new annotation in image pixel coordinates.
        let color = self.model.color;
        let w = ov_theme::STROKES[self.model.size].max(1.0);
        match tool {
            Tool::Text => {
                self.start_text(g, img_p);
                return ImgEditorAction::None;
            }
            Tool::Counter => {
                let r = ov_theme::COUNTER_R[self.model.size];
                self.push_annot(Annot::new(Shape::Counter { center: img_p, n: self.model.next_counter(), r }, color, w));
                self.invalidate();
                return ImgEditorAction::None;
            }
            Tool::Pixelate => {
                self.current = Some(Annot::new(Shape::Pixelate(img_p, img_p), color, w));
                self.sync_gpu(g);
                self.drag = Drag::Draw;
            }
            t => {
                let shape = match t {
                    Tool::Pen => Shape::Pen(vec![img_p]),
                    Tool::Highlighter => Shape::Highlighter(vec![img_p]),
                    Tool::Line => Shape::Line(img_p, img_p),
                    Tool::Arrow => Shape::Arrow(img_p, img_p),
                    Tool::Rect => Shape::Rect(img_p, img_p),
                    _ => Shape::Ellipse(img_p, img_p),
                };
                let width = if t == Tool::Highlighter { (w * 3.6).max(12.0) } else { w };
                self.current = Some(Annot::new(shape, color, width));
                self.drag = Drag::Draw;
            }
        }
        self.capture_mouse();
        self.invalidate();
        ImgEditorAction::None
    }

    fn on_up(&mut self, g: &Gfx, p: Pt) -> ImgEditorAction {
        self.mouse = p;
        let drag = std::mem::replace(&mut self.drag, Drag::None);
        self.release_mouse();
        let l = self.layout(g);
        let mut action = ImgEditorAction::None;

        match drag {
            Drag::Button(b) => {
                self.pressed = None;
                if self.button_at(&l, p) == Some(b) {
                    action = self.activate(g, b);
                }
            }
            Drag::MirrorAxis { moved: false, .. } => {
                // Single click on mirror axis grip toggles reflection direction!
                if let Some(m) = &mut self.model.mirror {
                    m.dir = match m.dir {
                        MirrorDir::Forward => MirrorDir::Reverse,
                        MirrorDir::Reverse => MirrorDir::Forward,
                    };
                }
            }
            Drag::RegionSelect { start } => {
                let end = self.model.camera.screen_to_img(l.well, self.model.w(), self.model.h(), p);
                let bounds = Rect::xywh(0.0, 0.0, self.model.w() as f32, self.model.h() as f32);
                let r = Rect::from_pts(start, end).round().intersect(&bounds);
                self.model.region.rect = r.filter(|r| r.w() >= 2.0 && r.h() >= 2.0);
            }
            Drag::Draw => {
                if let Some(a) = self.current.take() {
                    if a.is_meaningful() {
                        self.push_annot(a);
                    }
                }
            }
            Drag::Reshape { index, moved: true, before, .. } => {
                if self.model.annots.get(index).is_some_and(|a| a.is_meaningful()) {
                    self.model.push_snapshot(Snapshot { image: self.model.image.clone(), annots: before });
                } else {
                    self.model.annots = before;
                }
                self.model.annot_version += 1;
            }
            Drag::MoveAnnot { index, moved, before, .. } => match (index, moved) {
                (Some(_), true) => {
                    self.model.push_snapshot(Snapshot { image: self.model.image.clone(), annots: before });
                    self.model.annot_version += 1;
                }
                (Some(i), false) if self.model.tool == ModeTool::Annot(Tool::Text) => self.edit_text(i),
                _ => {}
            },
            _ => {}
        }
        self.invalidate();
        action
    }

    fn on_right(&mut self) {
        if !matches!(self.drag, Drag::None) {
            self.release_mouse();
            self.cancel_drag();
            return;
        }
        if self.text.is_some() {
            self.commit_text();
            self.invalidate();
            return;
        }
        if self.popover != Popover::None {
            self.popover = Popover::None;
            self.model.resize = None;
            self.invalidate();
        }
    }

    fn on_wheel(&mut self, g: &Gfx, delta: i32, p: Pt) {
        let l = self.layout(g);
        if !l.well.contains(p) || self.confirm {
            return;
        }
        let ctrl = key_down(VK_CONTROL);
        let is_draw_tool = matches!(
            self.model.tool,
            ModeTool::Annot(Tool::Pen | Tool::Highlighter | Tool::Arrow | Tool::Line | Tool::Rect | Tool::Ellipse | Tool::Text | Tool::Counter)
        );
        if !ctrl && is_draw_tool {
            let next = if delta > 0 { (self.model.size + 1).min(2) } else { self.model.size.saturating_sub(1) };
            if next != self.model.size {
                self.model.size = next;
                self.restyle_selected(Restyle::Size);
                if let Some(t) = &mut self.text {
                    if let Shape::Text { size, .. } = &mut t.annot.shape {
                        *size = ov_theme::TEXT_SIZES[next];
                    }
                    t.annot.invalidate();
                }
                self.invalidate();
            }
            return;
        }
        let steps = delta as f32 / 120.0;
        let factor = 1.18_f32.powf(steps);
        self.model.camera.zoom_at(l.well, self.model.w(), self.model.h(), p, factor);
        self.invalidate();
    }

    fn cancel_drag(&mut self) {
        let drag = std::mem::replace(&mut self.drag, Drag::None);
        match drag {
            Drag::Reshape { moved: true, before, .. } => {
                self.model.annots = before;
                self.model.annot_version += 1;
            }
            Drag::MoveAnnot { index, shift, moved: true, before, .. } => {
                match index {
                    Some(_) => self.model.annots = before,
                    None => {
                        if let Some(t) = &mut self.text {
                            t.annot.translate(shift.scale(-1.0));
                        }
                    }
                }
                self.model.annot_version += 1;
            }
            _ => {}
        }
        self.current = None;
        self.pressed = None;
        self.invalidate();
    }

    // ------------------------------------------------------------------ button actions

    fn activate(&mut self, g: &Gfx, b: Btn) -> ImgEditorAction {
        match b {
            Btn::AnnotTool(t) => {
                self.leave_image_modes(g);
                self.commit_text();
                self.model.tool = ModeTool::Annot(t);
                self.model.prev_tool = ModeTool::Annot(t);
                self.model.selected = None;
                self.popover = Popover::None;
                self.model.resize = None;
            }
            Btn::Eyedropper => {
                self.leave_image_modes(g);
                self.commit_text();
                if self.model.tool == ModeTool::Eyedropper {
                    self.model.tool = self.model.prev_tool;
                } else {
                    if !matches!(self.model.tool, ModeTool::Crop | ModeTool::Mirror) {
                        self.model.prev_tool = self.model.tool;
                    }
                    self.model.tool = ModeTool::Eyedropper;
                }
                self.popover = Popover::None;
            }
            Btn::Style => {
                self.model.resize = None;
                self.popover = if self.popover == Popover::Style { Popover::None } else { Popover::Style };
            }
            Btn::Swatch(i) => {
                self.model.set_palette_color(i);
                if let Some(t) = &mut self.text {
                    t.annot.color = self.model.color;
                }
                self.restyle_selected(Restyle::Color);
            }
            Btn::Size(i) => {
                self.model.size = i;
                self.popover = Popover::None;
                self.restyle_selected(Restyle::Size);
            }
            Btn::Crop => {
                if self.model.crop.is_some() {
                    self.cancel_active_mode(g);
                } else {
                    self.leave_image_modes(g);
                    self.commit_text();
                    self.prepare_mode_preview(g);
                    self.model.crop = Some(CropState::new(self.model.w(), self.model.h()));
                    self.model.tool = ModeTool::Crop;
                    self.model.selected = None;
                    self.popover = Popover::None;
                    self.fit_for_mode(g);
                }
            }
            Btn::Mirror => {
                if self.model.mirror.is_some() {
                    self.cancel_active_mode(g);
                } else {
                    self.leave_image_modes(g);
                    self.commit_text();
                    self.prepare_mode_preview(g);
                    self.model.mirror = Some(MirrorState::new(self.model.w(), self.model.h()));
                    self.model.tool = ModeTool::Mirror;
                    self.model.selected = None;
                    self.popover = Popover::None;
                    self.fit_for_mode(g);
                }
            }
            Btn::Region => {
                // Like Crop and Mirror: the mode's own button turns it off without applying.
                if self.model.tool == ModeTool::Region {
                    self.cancel_active_mode(g);
                    self.model.tool = ModeTool::Annot(Tool::Select);
                } else {
                    self.leave_image_modes(g);
                    self.commit_text();
                    self.model.tool = ModeTool::Region;
                    self.model.selected = None;
                    self.popover = Popover::None;
                }
            }
            Btn::RotCcw => self.transform_image(g, PatchOp::RotateCcw),
            Btn::RotCw => self.transform_image(g, PatchOp::RotateCw),
            Btn::FlipH => self.transform_image(g, PatchOp::FlipH),
            Btn::FlipV => self.transform_image(g, PatchOp::FlipV),
            Btn::Patch(op) => self.transform_selection(g, op),
            Btn::Resize => {
                if self.popover == Popover::Resize {
                    self.popover = Popover::None;
                    self.model.resize = None;
                } else {
                    self.leave_image_modes(g);
                    self.commit_text();
                    self.model.resize = Some(ResizePopover::open(self.model.w(), self.model.h()));
                    self.popover = Popover::Resize;
                    self.start_caret_timer();
                }
            }
            Btn::DimPill => return self.activate(g, Btn::Resize),
            Btn::MirrorSide(axis, dir) => {
                let (w, h) = (self.model.w(), self.model.h());
                if let Some(m) = &mut self.model.mirror {
                    m.set_axis(axis, w, h);
                    m.dir = dir;
                }
            }
            Btn::MirrorMode(mode) => {
                let (w, h) = (self.model.w(), self.model.h());
                let before = self.model.mirror.as_ref().map(|m| m.out_size(w, h));
                if let Some(m) = &mut self.model.mirror {
                    m.mode = mode;
                }
                if let Some(b) = before {
                    self.keep_mirror_side(b);
                }
            }
            Btn::CropAspect(preset) => {
                let (w, h) = (self.model.w(), self.model.h());
                if let Some(c) = &mut self.model.crop {
                    c.set_aspect(preset, w, h);
                }
            }
            Btn::CropFill(fill) => {
                if let Some(c) = &mut self.model.crop {
                    c.fill = fill;
                }
            }
            Btn::CropReset => {
                self.model.crop = Some(CropState::new(self.model.w(), self.model.h()));
            }
            Btn::RegionDup => self.duplicate_region(g),
            Btn::RegionClear => self.delete_region(g),
            Btn::ModeCancel => self.cancel_active_mode(g),
            Btn::ModeApply => self.apply_active_mode(g),
            Btn::ResizeW => {
                if let Some(rp) = &mut self.model.resize {
                    rp.focused = ResizeField::Width;
                    rp.w_box.select_all();
                }
                self.start_caret_timer();
            }
            Btn::ResizeH => {
                if let Some(rp) = &mut self.model.resize {
                    rp.focused = ResizeField::Height;
                    rp.h_box.select_all();
                }
                self.start_caret_timer();
            }
            Btn::ResizeLock => {
                if let Some(rp) = &mut self.model.resize {
                    rp.lock_aspect = !rp.lock_aspect;
                    if rp.lock_aspect {
                        rp.sync_locked();
                    }
                }
            }
            Btn::ResizePct(pct) => {
                if let Some(rp) = &mut self.model.resize {
                    rp.set_percent(pct);
                }
            }
            Btn::ResizeApply => {
                if let Some((nw, nh)) = self.model.resize.as_ref().and_then(|rp| rp.target_size()) {
                    self.popover = Popover::None;
                    self.model.resize = None;
                    if let Ok(resized) = self.bake_resize(g, nw, nh) {
                        self.model.apply_resized(resized);
                        self.sync_gpu(g);
                        self.set_title(None);
                    }
                }
            }
            Btn::ZoomOut => {
                let l = self.layout(g);
                self.model.camera.zoom_at(l.well, self.model.w(), self.model.h(), l.well.center(), 1.0 / 1.25);
            }
            Btn::ZoomIn => {
                let l = self.layout(g);
                self.model.camera.zoom_at(l.well, self.model.w(), self.model.h(), l.well.center(), 1.25);
            }
            Btn::ZoomReset => self.model.camera.set_100(),
            Btn::ZoomFit => {
                let l = self.layout(g);
                self.model.camera.fit(l.well, self.model.w(), self.model.h(), 24.0 * self.s(), false);
            }
            Btn::Undo => {
                self.commit_text();
                self.preview_bmp = None;
                self.model.undo();
                self.sync_gpu(g);
                self.set_title(None);
            }
            Btn::Redo => {
                self.commit_text();
                self.preview_bmp = None;
                self.model.redo();
                self.sync_gpu(g);
                self.set_title(None);
            }
            Btn::FmtPng => self.model.format = Format::Png,
            Btn::FmtJpg => self.model.format = Format::Jpg,
            Btn::Discard => {
                if !self.model.dirty || self.discard_armed {
                    return ImgEditorAction::Discard;
                }
                self.discard_armed = true;
                if !self.hwnd.is_invalid() {
                    unsafe {
                        SetTimer(Some(self.hwnd), TIMER_DISCARD, 3500, None);
                    }
                }
            }
            Btn::Save => return self.export_action(g, false),
            Btn::Copy => return self.export_action(g, true),
            Btn::DlgDiscard => return ImgEditorAction::Discard,
            Btn::DlgKeep => self.confirm = false,
            Btn::CropAngle => {}
        }
        self.invalidate();
        ImgEditorAction::None
    }

    fn has_selection(&self) -> bool {
        self.model.tool == ModeTool::Region && (self.model.region.patch.is_some() || self.model.region.rect.is_some())
    }

    /// Keyboard rotate / flip: the Region selection if there is one, else the whole image.
    fn transform_target(&mut self, g: &Gfx, op: PatchOp) {
        if self.has_selection() {
            self.transform_selection(g, op);
        } else {
            self.transform_image(g, op);
        }
    }

    /// Moves the mirror split. In Extend mode the output grows or shrinks with the split; the
    /// camera keeps the kept side (left / top for Forward, right / bottom for Reverse) where it
    /// is on screen, so the axis follows the pointer instead of the edges moving under it.
    fn set_mirror_pos(&mut self, raw: f32, snap_tol: f32, allow_snap: bool) {
        let (iw, ih) = (self.model.w(), self.model.h());
        let Some(m) = &mut self.model.mirror else { return };
        let before = m.out_size(iw, ih);
        m.set_pos(raw, iw, ih, snap_tol, allow_snap);
        if m.mode == MirrorMode::Extend {
            self.keep_mirror_side(before);
        }
    }

    /// Pans so the kept side of the mirror (left / top for Forward, right / bottom for
    /// Reverse) stays where it is on screen while the output changes size from `before`.
    fn keep_mirror_side(&mut self, before: (u32, u32)) {
        let (iw, ih) = (self.model.w(), self.model.h());
        let Some(m) = &self.model.mirror else { return };
        let after = m.out_size(iw, ih);
        let sign = if m.dir == MirrorDir::Forward { 0.5 } else { -0.5 };
        let z = self.model.camera.zoom;
        let d = Pt::new((after.0 as f32 - before.0 as f32) * z * sign, (after.1 as f32 - before.1 as f32) * z * sign);
        if d.x != 0.0 || d.y != 0.0 {
            self.model.camera.pan = self.model.camera.pan.add(d);
            self.model.camera.fit_mode = false;
        }
    }

    /// Opening Crop or Mirror from a fitted view fits again with room for the handles and
    /// the floating bar.
    fn fit_for_mode(&mut self, g: &Gfx) {
        self.mode_zoom = None;
        if self.model.camera.fit_mode {
            let l = self.layout(g);
            self.model.camera.fit(l.well, self.model.w(), self.model.h(), 64.0 * self.s(), true);
            self.mode_zoom = Some(self.model.camera.zoom);
        }
    }

    /// Leaving Crop or Mirror (applied or not) undoes `fit_for_mode`: a snip that fits is
    /// back at a crisp 100%. Not when the zoom was changed meanwhile.
    fn end_mode_view(&mut self, g: &Gfx) {
        if let Some(z) = self.mode_zoom.take() {
            if (self.model.camera.zoom - z).abs() < 1e-4 {
                let l = self.layout(g);
                self.model.camera.fit(l.well, self.model.w(), self.model.h(), 24.0 * self.s(), true);
            }
        }
    }

    /// Rotates / flips the Region selection, lifting it into a floating patch first.
    fn transform_selection(&mut self, g: &Gfx, op: PatchOp) {
        self.commit_text();
        if self.model.region.patch.is_none() && self.model.region.rect.is_some() {
            self.model.lift_region(false);
        }
        if self.model.transform_patch(op) {
            self.sync_gpu(g);
        }
    }

    /// Lossless rotate / flip of the whole image and its live annotations. An open mode is
    /// applied first, like any other way of leaving it.
    fn transform_image(&mut self, g: &Gfx, op: PatchOp) {
        self.commit_text();
        self.leave_image_modes(g);
        match op {
            PatchOp::FlipH => self.model.flip_h(Some(g)),
            PatchOp::FlipV => self.model.flip_v(Some(g)),
            PatchOp::RotateCw => self.model.rotate_cw(Some(g)),
            PatchOp::RotateCcw => self.model.rotate_ccw(Some(g)),
        }
        self.sync_gpu(g);
        if self.model.camera.fit_mode {
            let l = self.layout(g);
            self.model.camera.fit(l.well, self.model.w(), self.model.h(), 24.0 * self.s(), true);
        }
        self.set_title(None);
    }

    fn apply_active_mode(&mut self, g: &Gfx) {
        if let Some(m) = self.model.mirror.take() {
            let before = Snapshot { image: self.model.image.clone(), annots: self.model.annots.clone() };
            if let Ok(baked) = self.bake_composite(g) {
                self.model.apply_mirror_on(&baked, &m, before);
                self.preview_bmp = None;
                self.sync_gpu(g);
                self.set_title(None);
            }
            self.model.tool = ModeTool::Annot(Tool::Select);
            self.end_mode_view(g);
            return;
        }
        if let Some(c) = self.model.crop.take() {
            if c.angle_deg.abs() <= 0.01 {
                self.model.apply_axis_crop(&c);
            } else {
                let before = Snapshot { image: self.model.image.clone(), annots: self.model.annots.clone() };
                if let Ok(baked) = self.bake_crop_straighten(g, &c) {
                    self.model.commit_baked(baked, before);
                }
            }
            self.preview_bmp = None;
            self.sync_gpu(g);
            self.set_title(None);
            self.end_mode_view(g);
            self.model.tool = ModeTool::Annot(Tool::Select);
            return;
        }
        if self.model.region.patch.is_some() {
            self.model.stamp_patch();
            self.sync_gpu(g);
        }
    }

    fn cancel_active_mode(&mut self, g: &Gfx) {
        if self.model.mirror.take().is_some() || self.model.crop.take().is_some() {
            self.preview_bmp = None;
            self.model.tool = ModeTool::Annot(Tool::Select);
            self.end_mode_view(g);
            return;
        }
        if self.model.cancel_patch() {
            return;
        }
        self.model.region.rect = None;
    }

    /// Leaving Crop, Mirror or a floating Region patch by any route other than Cancel / Esc
    /// (another tool, a rail action, paste, export) applies it; undo reverts it in one step.
    fn leave_image_modes(&mut self, g: &Gfx) {
        if self.model.mirror.is_some() || self.model.crop.is_some() || self.model.region.patch.is_some() {
            self.apply_active_mode(g);
        }
        self.model.region.rect = None;
    }

    fn duplicate_region(&mut self, g: &Gfx) {
        if self.model.region.patch.is_some() {
            // Stamp current patch, then spawn a fresh duplicate offset slightly.
            let prev = self.model.region.patch.as_ref().map(|p| (p.pixels.clone(), p.rect));
            self.model.stamp_patch();
            self.sync_gpu(g);
            if let Some((px, r)) = prev {
                self.model.paste_patch((*px).clone());
                if let Some(p) = &mut self.model.region.patch {
                    p.rect = r.offset(14.0, 14.0);
                    self.model.region.rect = Some(p.rect);
                }
                self.sync_gpu(g);
            }
        } else if self.model.region.rect.is_some() && self.model.lift_region(true) {
            if let Some(p) = &mut self.model.region.patch {
                p.rect = p.rect.offset(14.0, 14.0);
                self.model.region.rect = Some(p.rect);
            }
            self.sync_gpu(g);
        }
    }

    fn delete_region(&mut self, g: &Gfx) {
        if let Some(p) = self.model.region.patch.take() {
            // If it was lifted, keep the hole as one undo step; if pasted/dup, just drop it.
            if p.lifted_base.is_some() {
                let before = Snapshot { image: p.orig_image, annots: p.orig_annots };
                self.model.push_snapshot(before);
            } else {
                self.model.image = p.orig_image;
                self.model.annots = p.orig_annots;
                self.model.image_version += 1;
                self.model.annot_version += 1;
            }
            self.model.region.rect = None;
            self.sync_gpu(g);
        } else if self.model.clear_selection() {
            self.sync_gpu(g);
        }
    }

    fn copy_region_to_clipboard(&mut self, g: &Gfx, cut: bool) -> bool {
        if self.model.tool != ModeTool::Region {
            return false;
        }
        if let Some(p) = &self.model.region.patch {
            clipboard::set_image_only(self.hwnd, &p.pixels.pixels, p.pixels.w, p.pixels.h);
            if cut {
                self.delete_region(g);
            }
            return true;
        }
        if let Some(r) = self.model.region.rect {
            if let Ok(baked) = self.bake_composite(g) {
                let rr = r.round();
                let patch = baked.extract_region(rr.x0 as i32, rr.y0 as i32, rr.w().max(1.0) as u32, rr.h().max(1.0) as u32);
                clipboard::set_image_only(self.hwnd, &patch.pixels, patch.w, patch.h);
                if cut {
                    self.delete_region(g);
                }
                return true;
            }
        }
        false
    }

    fn paste_from_clipboard(&mut self, g: &Gfx) {
        match clipboard::get_image(self.hwnd) {
            Ok(Some(img)) => self.paste_image(g, img),
            Ok(None) => {}
            Err(e) => crate::app::report_error(&format!("Couldn't paste image: {e}")),
        }
    }

    /// Floats `img` as a new patch over the image (under the live annotations).
    fn paste_image(&mut self, g: &Gfx, img: ImageBuf) {
        self.commit_text();
        self.leave_image_modes(g);
        self.model.paste_patch(img);
        self.sync_gpu(g);
        self.invalidate();
    }

    fn export_action(&mut self, g: &Gfx, copy: bool) -> ImgEditorAction {
        self.commit_text();
        // WYSIWYG: commit any active Mirror / Crop / Floating Patch before exporting.
        if self.model.mirror.is_some() || self.model.crop.is_some() || self.model.region.patch.is_some() {
            self.apply_active_mode(g);
        }
        let baked = match self.bake_composite(g) {
            Ok(b) => b,
            Err(e) => {
                crate::app::report_error(&format!("Rendering the edited image failed: {e}"));
                return ImgEditorAction::None;
            }
        };
        let (anchor, scale) = self.toast_anchor();
        ImgEditorAction::Export {
            pbgra: baked.pixels,
            w: baked.w,
            h: baked.h,
            format: self.model.format,
            copy,
            anchor,
            scale,
        }
    }

    fn on_drop_files(&mut self, g: &Gfx, hdrop: HDROP) -> ImgEditorAction {
        let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
        if count == 0 {
            return ImgEditorAction::None;
        }
        let mut buf = [0u16; 1024];
        let n = unsafe { DragQueryFileW(hdrop, 0, Some(&mut buf)) } as usize;
        let path = PathBuf::from(String::from_utf16_lossy(&buf[..n]));
        if !crate::imageio::is_image_path(&path) {
            return ImgEditorAction::None;
        }
        // Shift+Drop pastes the dropped image as a floating patch; plain drop opens it!
        if key_down(VK_SHIFT) {
            match crate::imageio::decode_file(&path) {
                Ok(img) => self.paste_image(g, img),
                Err(e) => crate::app::report_error(&e),
            }
            return ImgEditorAction::None;
        }
        if self.model.dirty {
            return ImgEditorAction::OpenFile(path);
        }
        match crate::imageio::decode_file(&path) {
            Ok(img) => {
                let ui = UiState::load();
                let name = path.file_name().and_then(|s| s.to_str());
                self.model = Model::new(img, Vec::new(), &ui, false);
                self.preview_bmp = None;
                self.sync_gpu(g);
                self.fit_initial(g);
                self.set_title(name);
                self.invalidate();
            }
            Err(e) => crate::app::report_error(&e),
        }
        ImgEditorAction::None
    }

    // ------------------------------------------------------------------ keyboard input

    fn on_key(&mut self, g: &Gfx, vk: VIRTUAL_KEY) -> ImgEditorAction {
        let ctrl = key_down(VK_CONTROL);
        let shift = key_down(VK_SHIFT);
        let alt = key_down(VK_MENU);

        if self.confirm {
            match vk {
                VK_ESCAPE => {
                    self.confirm = false;
                    self.invalidate();
                }
                VK_RETURN => return ImgEditorAction::Discard,
                _ => {}
            }
            return ImgEditorAction::None;
        }

        if self.popover == Popover::Resize {
            return self.on_resize_key(g, vk, ctrl, shift);
        }

        if self.text.is_some() {
            return self.on_text_key(g, vk, ctrl);
        }

        if !matches!(self.drag, Drag::None) && vk != VK_ESCAPE {
            return ImgEditorAction::None;
        }

        // Alt + arrows / H / V: rotate & flip (the Region selection if there is one, else the image)
        if alt && !ctrl {
            match vk {
                VK_LEFT => {
                    self.transform_target(g, PatchOp::RotateCcw);
                    self.invalidate();
                    return ImgEditorAction::None;
                }
                VK_RIGHT => {
                    self.transform_target(g, PatchOp::RotateCw);
                    self.invalidate();
                    return ImgEditorAction::None;
                }
                VK_H => {
                    self.transform_target(g, PatchOp::FlipH);
                    self.invalidate();
                    return ImgEditorAction::None;
                }
                VK_V => {
                    self.transform_target(g, PatchOp::FlipV);
                    self.invalidate();
                    return ImgEditorAction::None;
                }
                _ => {}
            }
        }

        // Arrow nudging: the straighten angle in Crop (0.1°, Shift = 1°), the split in Mirror
        // (1 px, Shift = 10 px), a floating patch.
        if !alt && !ctrl && matches!(vk, VK_LEFT | VK_RIGHT) && self.text.is_none() {
            let (w, h) = (self.model.w(), self.model.h());
            if let Some(c) = &mut self.model.crop {
                let step = if shift { 1.0 } else { 0.1 };
                let d = if vk == VK_LEFT { -step } else { step };
                c.set_angle(((c.angle_deg + d) * 10.0).round() / 10.0, w, h);
                self.invalidate();
                return ImgEditorAction::None;
            }
        }
        if !alt && !ctrl && matches!(vk, VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN) {
            let step = if shift { 10 } else { 1 };
            if let Some(m) = &self.model.mirror {
                let d = match (m.axis, vk) {
                    (MirrorAxis::Vertical, VK_LEFT) => -step,
                    (MirrorAxis::Vertical, VK_RIGHT) => step,
                    (MirrorAxis::Horizontal, VK_UP) => -step,
                    (MirrorAxis::Horizontal, VK_DOWN) => step,
                    _ => 0,
                };
                if d != 0 {
                    let raw = (m.pos + d) as f32;
                    self.set_mirror_pos(raw, 0.0, false);
                    self.invalidate();
                    return ImgEditorAction::None;
                }
            }
            if let Some(p) = &self.model.region.patch {
                let orig = p.rect;
                let (dx, dy) = match vk {
                    VK_LEFT => (-step as f32, 0.0),
                    VK_RIGHT => (step as f32, 0.0),
                    VK_UP => (0.0, -step as f32),
                    _ => (0.0, step as f32),
                };
                self.model.move_patch(orig, dx, dy, 0.0, false);
                self.invalidate();
                return ImgEditorAction::None;
            }
        }

        match vk {
            VK_ESCAPE => {
                if self.popover != Popover::None {
                    self.popover = Popover::None;
                    self.model.resize = None;
                } else if !matches!(self.drag, Drag::None) {
                    self.release_mouse();
                    self.cancel_drag();
                } else if self.model.mirror.is_some() || self.model.crop.is_some() || self.model.region.patch.is_some() || self.model.region.rect.is_some() {
                    self.cancel_active_mode(g);
                } else if self.model.selected.is_some() {
                    self.model.selected = None;
                } else if self.model.tool == ModeTool::Eyedropper {
                    self.model.tool = self.model.prev_tool;
                } else {
                    // Nothing left to back out of: close, as the recording editor does.
                    return self.request_close();
                }
            }
            VK_RETURN => {
                if self.model.mirror.is_some() || self.model.crop.is_some() || self.model.region.patch.is_some() {
                    self.apply_active_mode(g);
                }
            }
            VK_DELETE | VK_BACK => {
                if self.model.tool == ModeTool::Region && (self.model.region.patch.is_some() || self.model.region.rect.is_some()) {
                    self.delete_region(g);
                } else if self.model.selected.is_some() {
                    self.delete_selected();
                }
            }
            _ if ctrl && vk == VK_Z && !shift => {
                return self.activate(g, Btn::Undo);
            }
            _ if ctrl && (vk == VK_Y || (shift && vk == VK_Z)) => {
                return self.activate(g, Btn::Redo);
            }
            _ if ctrl && vk == VK_S => {
                return self.export_action(g, false);
            }
            _ if ctrl && vk == VK_C => {
                if !self.copy_region_to_clipboard(g, false) {
                    return self.export_action(g, true);
                }
            }
            _ if ctrl && vk == VK_X => {
                self.copy_region_to_clipboard(g, true);
            }
            _ if ctrl && vk == VK_V => {
                self.paste_from_clipboard(g);
            }
            _ if ctrl && vk == VK_D => {
                self.duplicate_region(g);
            }
            _ if ctrl && vk == VK_A => {
                self.leave_image_modes(g);
                self.model.tool = ModeTool::Region;
                self.model.region.rect = Some(Rect::xywh(0.0, 0.0, self.model.w() as f32, self.model.h() as f32));
            }
            _ if ctrl && (vk == VK_OEM_PLUS || vk == VK_ADD) => {
                return self.activate(g, Btn::ZoomIn);
            }
            _ if ctrl && (vk == VK_OEM_MINUS || vk == VK_SUBTRACT) => {
                return self.activate(g, Btn::ZoomOut);
            }
            _ if ctrl && (vk == VK_0 || vk == VK_NUMPAD0) => {
                return self.activate(g, Btn::ZoomFit);
            }
            _ if ctrl && (vk == VK_1 || vk == VK_NUMPAD1) => {
                return self.activate(g, Btn::ZoomReset);
            }
            VK_OEM_4 if !ctrl && !alt => {
                self.model.size = self.model.size.saturating_sub(1);
                self.restyle_selected(Restyle::Size);
            }
            VK_OEM_6 if !ctrl && !alt => {
                self.model.size = (self.model.size + 1).min(2);
                self.restyle_selected(Restyle::Size);
            }
            _ if !ctrl && !alt && (0x31..0x31 + ov_theme::PALETTE.len() as u16).contains(&vk.0) => {
                self.model.set_palette_color((vk.0 - 0x31) as usize);
                self.restyle_selected(Restyle::Color);
            }
            _ if !ctrl && !alt && !shift => match vk {
                VK_S => return self.activate(g, Btn::AnnotTool(Tool::Select)),
                VK_P => return self.activate(g, Btn::AnnotTool(Tool::Pen)),
                VK_H => return self.activate(g, Btn::AnnotTool(Tool::Highlighter)),
                VK_A => return self.activate(g, Btn::AnnotTool(Tool::Arrow)),
                VK_L => return self.activate(g, Btn::AnnotTool(Tool::Line)),
                VK_R => return self.activate(g, Btn::AnnotTool(Tool::Rect)),
                VK_E => return self.activate(g, Btn::AnnotTool(Tool::Ellipse)),
                VK_T => return self.activate(g, Btn::AnnotTool(Tool::Text)),
                VK_N => return self.activate(g, Btn::AnnotTool(Tool::Counter)),
                VK_B => return self.activate(g, Btn::AnnotTool(Tool::Pixelate)),
                VK_I => return self.activate(g, Btn::Eyedropper),
                VK_C => return self.activate(g, Btn::Crop),
                VK_M => return self.activate(g, Btn::Mirror),
                VK_G => return self.activate(g, Btn::Region),
                _ => {}
            },
            _ => {}
        }
        self.invalidate();
        ImgEditorAction::None
    }

    fn on_resize_key(&mut self, g: &Gfx, vk: VIRTUAL_KEY, ctrl: bool, shift: bool) -> ImgEditorAction {
        match vk {
            VK_ESCAPE => {
                self.popover = Popover::None;
                self.model.resize = None;
            }
            VK_RETURN => return self.activate(g, Btn::ResizeApply),
            VK_TAB => {
                if let Some(rp) = &mut self.model.resize {
                    rp.focused = match rp.focused {
                        ResizeField::Width => ResizeField::Height,
                        ResizeField::Height => ResizeField::Width,
                    };
                    rp.active_box_mut().select_all();
                }
            }
            VK_BACK => {
                if let Some(rp) = &mut self.model.resize {
                    rp.active_box_mut().backspace(ctrl);
                    rp.sync_locked();
                }
            }
            VK_DELETE => {
                if let Some(rp) = &mut self.model.resize {
                    rp.active_box_mut().delete(ctrl);
                    rp.sync_locked();
                }
            }
            VK_LEFT => {
                if let Some(rp) = &mut self.model.resize {
                    rp.active_box_mut().left(ctrl, shift);
                }
            }
            VK_RIGHT => {
                if let Some(rp) = &mut self.model.resize {
                    rp.active_box_mut().right(ctrl, shift);
                }
            }
            VK_HOME => {
                if let Some(rp) = &mut self.model.resize {
                    rp.active_box_mut().move_to(0, shift);
                }
            }
            VK_END => {
                if let Some(rp) = &mut self.model.resize {
                    let len = rp.active_box_mut().len();
                    rp.active_box_mut().move_to(len, shift);
                }
            }
            _ if ctrl && vk == VK_A => {
                if let Some(rp) = &mut self.model.resize {
                    rp.active_box_mut().select_all();
                }
            }
            _ => {}
        }
        self.caret_on = true;
        self.invalidate();
        ImgEditorAction::None
    }

    fn on_char(&mut self, ch: u32) {
        if self.popover == Popover::Resize {
            if let Some(c) = char::from_u32(ch) {
                if c.is_ascii_digit() {
                    if let Some(rp) = &mut self.model.resize {
                        let s = c.to_string();
                        if rp.active_box_mut().insert(&s) {
                            rp.sync_locked();
                        }
                    }
                    self.caret_on = true;
                    self.invalidate();
                }
            }
            return;
        }
        let Some(t) = &mut self.text else { return };
        match ch {
            0x08 => {
                let c = t.caret;
                if let Some(prev) = t.text()[..c].chars().next_back() {
                    let start = c - prev.len_utf8();
                    t.text_mut().replace_range(start..c, "");
                    t.caret = start;
                }
            }
            0x0D => {
                if !key_down(VK_CONTROL) {
                    let c = t.caret;
                    t.text_mut().insert(c, '\n');
                    t.caret += 1;
                }
            }
            c if c >= 0x20 && c != 0x7F => {
                if let Some(chr) = char::from_u32(c) {
                    let pos = t.caret;
                    t.text_mut().insert(pos, chr);
                    t.caret += chr.len_utf8();
                }
            }
            _ => return,
        }
        self.caret_on = true;
        self.invalidate();
    }

    // ------------------------------------------------------------------ annotation helpers

    fn push_annot(&mut self, a: Annot) {
        self.model.push_current();
        self.model.annots.push(a);
        self.model.annot_version += 1;
    }

    fn select_annot(&mut self, i: usize) {
        let Some(a) = self.model.annots.get(i) else { return };
        let color = a.color;
        let shape = a.shape.clone();
        let width = a.width;
        self.model.selected = Some(i);
        self.model.set_custom_color(color);
        let value = match &shape {
            Shape::Text { size, .. } => *size,
            Shape::Counter { r, .. } => *r,
            Shape::Pixelate(..) => return,
            _ => width,
        };
        self.model.size = (0..3)
            .min_by(|&x, &y| (size_value(&shape, x) - value).abs().total_cmp(&(size_value(&shape, y) - value).abs()))
            .unwrap_or(self.model.size);
    }

    fn restyle_selected(&mut self, part: Restyle) {
        let Some(i) = self.model.selected.filter(|_| matches!(self.drag, Drag::None)) else { return };
        let Some(a) = self.model.annots.get(i) else { return };
        let mut n = a.clone();
        match (part, &mut n.shape) {
            (_, Shape::Pixelate(..)) => return,
            (Restyle::Color, _) => n.color = self.model.color,
            (Restyle::Size, Shape::Text { size, .. }) => *size = size_value(&a.shape, self.model.size),
            (Restyle::Size, Shape::Counter { r, .. }) => *r = size_value(&a.shape, self.model.size),
            (Restyle::Size, _) => n.width = size_value(&a.shape, self.model.size),
        }
        if n.summary() == a.summary() {
            return;
        }
        self.model.push_current();
        self.model.annots[i] = n;
        self.model.annot_version += 1;
    }

    fn delete_selected(&mut self) {
        let Some(i) = self.model.selected.take() else { return };
        if i < self.model.annots.len() {
            self.model.push_current();
            self.model.annots.remove(i);
            self.hover_annot = None;
            self.model.annot_version += 1;
        }
    }

    fn start_text(&mut self, g: &Gfx, img_p: Pt) {
        let tol = 4.0 * self.s() / self.model.camera.zoom.max(0.05);
        if let Some(i) = self
            .model
            .annots
            .iter()
            .rposition(|a| matches!(a.shape, Shape::Text { .. }) && a.bounds(g).inflate(tol).contains(img_p))
        {
            self.edit_text(i);
            return;
        }
        let size = ov_theme::TEXT_SIZES[self.model.size];
        let w = ov_theme::STROKES[self.model.size].max(1.0);
        let annot = Annot::new(
            Shape::Text { pos: Pt::new(img_p.x.round(), (img_p.y - size * 0.65).round()), text: String::new(), size },
            self.model.color,
            w,
        );
        self.open_text(annot, None);
    }

    fn edit_text(&mut self, i: usize) {
        if i >= self.model.annots.len() {
            return;
        }
        let before = self.model.annots.clone();
        let annot = self.model.annots.remove(i);
        let orig = annot.summary();
        self.hover_annot = None;
        self.model.selected = None;
        self.open_text(annot, Some((before, orig)));
    }

    fn open_text(&mut self, annot: Annot, before: Option<(Vec<Annot>, u64)>) {
        let caret = match &annot.shape {
            Shape::Text { text, .. } => text.len(),
            _ => 0,
        };
        self.text = Some(TextEdit { annot, caret, before });
        self.model.annot_version += 1;
        self.start_caret_timer();
        self.invalidate();
    }

    fn commit_text(&mut self) {
        let Some(t) = self.text.take() else { return };
        self.model.annot_version += 1;
        let keep = t.annot.is_meaningful();
        match t.before {
            None => {
                if keep {
                    self.push_annot(t.annot);
                }
            }
            Some((before, orig)) => {
                if keep && t.annot.summary() == orig {
                    self.model.annots = before;
                    return;
                }
                if keep {
                    self.model.annots.push(t.annot);
                }
                self.model.push_snapshot(Snapshot { image: self.model.image.clone(), annots: before });
            }
        }
    }

    fn discard_text(&mut self) {
        if let Some(t) = self.text.take() {
            if let Some((before, _)) = t.before {
                self.model.annots = before;
            }
            self.model.annot_version += 1;
        }
    }

    fn on_text_key(&mut self, g: &Gfx, vk: VIRTUAL_KEY, ctrl: bool) -> ImgEditorAction {
        let Some(t) = &mut self.text else { return ImgEditorAction::None };
        match vk {
            VK_ESCAPE => self.commit_text(),
            VK_RETURN if ctrl => self.commit_text(),
            _ if ctrl && vk == VK_C => {
                self.commit_text();
                return self.export_action(g, true);
            }
            _ if ctrl && vk == VK_S => {
                self.commit_text();
                return self.export_action(g, false);
            }
            _ if ctrl && vk == VK_Z => self.discard_text(),
            VK_LEFT => {
                if let Some(c) = t.text()[..t.caret].chars().next_back() {
                    t.caret -= c.len_utf8();
                }
            }
            VK_RIGHT => {
                if let Some(c) = t.text()[t.caret..].chars().next() {
                    t.caret += c.len_utf8();
                }
            }
            VK_HOME => t.caret = t.text()[..t.caret].rfind('\n').map(|i| i + 1).unwrap_or(0),
            VK_END => {
                let c = t.caret;
                t.caret = t.text()[c..].find('\n').map(|i| c + i).unwrap_or(t.text().len());
            }
            VK_DELETE => {
                let c = t.caret;
                if let Some(ch) = t.text()[c..].chars().next() {
                    t.text_mut().replace_range(c..c + ch.len_utf8(), "");
                }
            }
            _ => return ImgEditorAction::None,
        }
        self.caret_on = true;
        self.invalidate();
        ImgEditorAction::None
    }
}

fn size_value(shape: &Shape, k: usize) -> f32 {
    let w = ov_theme::STROKES[k].max(1.0);
    match shape {
        Shape::Text { .. } => ov_theme::TEXT_SIZES[k],
        Shape::Counter { .. } => ov_theme::COUNTER_R[k],
        Shape::Highlighter(_) => (w * 3.6).max(12.0),
        _ => w,
    }
}

#[cfg(feature = "devtools")]
impl ImageEditor {
    /// Headless offscreen editor for the developer harness (no HWND shown).
    pub fn dev_new(g: &Gfx, image: ImageBuf, annots: Vec<Annot>, w: u32, h: u32, dark: bool) -> Result<ImageEditor> {
        let mut ed = ImageEditor::new(g, HWND::default(), image, annots, &UiState::default(), true)?;
        ed.theme = Theme::new(dark, None);
        ed.size = (w, h);
        ed.fit_initial(g);
        ed.sync_gpu(g);
        Ok(ed)
    }

    pub fn dev_frame(&mut self, g: &Gfx) -> Result<(Vec<u8>, u32, u32)> {
        self.sync_gpu(g);
        let l = self.layout(g);
        let (w, h) = self.size;
        let px = g.render_offscreen(w, h, || {
            self.draw(g, &l);
        })?;
        Ok((px, w, h))
    }

    pub fn dev_enter_mirror(&mut self, g: &Gfx, axis: MirrorAxis, pos: i32, dir: MirrorDir, mode: MirrorMode) {
        self.cancel_active_mode(g);
        self.prepare_mode_preview(g);
        self.model.mirror = Some(MirrorState { axis, pos, dir, mode, snapped: false });
        self.model.tool = ModeTool::Mirror;
    }

    pub fn dev_enter_crop(&mut self, g: &Gfx, rect: Rect, angle_deg: f32, fill: BgFill) {
        self.cancel_active_mode(g);
        self.prepare_mode_preview(g);
        self.model.crop = Some(CropState { rect, angle_deg, aspect: AspectPreset::Free, fill, custom_rect: true });
        self.model.tool = ModeTool::Crop;
        let l = self.layout(g);
        self.model.camera.fit(l.well, self.model.w(), self.model.h(), 72.0 * self.s(), true);
    }

    pub fn dev_apply_mode(&mut self, g: &Gfx) {
        self.apply_active_mode(g);
    }

    pub fn dev_open_resize(&mut self) {
        self.model.resize = Some(ResizePopover::open(self.model.w(), self.model.h()));
        self.popover = Popover::Resize;
    }

    pub fn dev_rotate_cw(&mut self, g: &Gfx) {
        self.transform_image(g, PatchOp::RotateCw);
    }

    pub fn dev_flip_h(&mut self, g: &Gfx) {
        self.transform_image(g, PatchOp::FlipH);
    }

    /// Picks the Select tool the way a click on its button does (applies any open mode).
    pub fn dev_pick_select(&mut self, g: &Gfx) {
        self.activate(g, Btn::AnnotTool(Tool::Select));
    }

    /// Moves the mirror split as a drag or arrow key would.
    pub fn dev_drag_mirror_to(&mut self, pos: i32) {
        self.set_mirror_pos(pos as f32, 0.0, false);
    }

    /// Screen x of the mirror axis (vertical axis) as drawn.
    pub fn dev_mirror_axis_x(&self, g: &Gfx) -> Option<f32> {
        let m = self.model.mirror.as_ref()?;
        let l = self.layout(g);
        let (ow, oh) = m.out_size(self.model.w(), self.model.h());
        let out_r = self.model.camera.image_rect(l.well, ow, oh);
        Some(match m.mode {
            MirrorMode::Replace => out_r.x0 + m.pos as f32 * self.model.camera.zoom,
            MirrorMode::Extend => out_r.cx(),
        })
    }

    pub fn dev_undo(&mut self, g: &Gfx) {
        self.activate(g, Btn::Undo);
    }

    pub fn dev_resize(&mut self, g: &Gfx, nw: u32, nh: u32) -> Result<()> {
        let r = self.bake_resize(g, nw, nh)?;
        self.model.apply_resized(r);
        self.sync_gpu(g);
        Ok(())
    }

    pub fn dev_bake(&mut self, g: &Gfx) -> Result<ImageBuf> {
        self.bake_composite(g)
    }

    pub fn dev_set_mirror_pos(&mut self, pos: i32) {
        let half = self.model.w() as i32 / 2;
        if let Some(m) = &mut self.model.mirror {
            m.pos = pos;
            m.snapped = pos == half;
        }
    }

    pub fn dev_enter_region_patch(&mut self, g: &Gfx, rect: Rect) {
        self.cancel_active_mode(g);
        self.model.tool = ModeTool::Region;
        self.model.region.rect = Some(rect);
        if self.model.lift_region(true) {
            self.model.transform_patch(PatchOp::FlipH);
            if let Some(p) = &mut self.model.region.patch {
                p.rect = p.rect.offset(rect.w(), 0.0);
                self.model.region.rect = Some(p.rect);
            }
            self.sync_gpu(g);
        }
    }

    /// Client-pixel rectangle of a control or of something on the canvas, for the live
    /// harness's synthetic pointer: `rail:<crop|mirror|region|rotccw|rotcw|fliph|flipv>`,
    /// `tool:<select|pen|arrow|rect|text>`, `pill:<replace|extend|apply|cancel|lr|rl|tb|bt|dup>`,
    /// `bar:<undo|redo|save|copy|fit|dim|png|jpg>`, `slider` (the straighten track's usable
    /// span), `axis` (the mirror split as drawn), `crop`, `region`, `patch`, `image`, `well`, `pill`.
    pub fn dev_rect(&self, g: &Gfx, what: &str) -> Option<Rect> {
        let l = self.layout(g);
        let btn = |b: Btn| l.items.iter().chain(&l.pill_items).chain(&l.pop_items).find(|(x, _)| *x == b).map(|(_, r)| *r);
        let s = self.s();
        let (iw, ih) = (self.model.w(), self.model.h());
        Some(match what {
            "rail:crop" => btn(Btn::Crop)?,
            "rail:mirror" => btn(Btn::Mirror)?,
            "rail:region" => btn(Btn::Region)?,
            "rail:rotccw" => btn(Btn::RotCcw)?,
            "rail:rotcw" => btn(Btn::RotCw)?,
            "rail:fliph" => btn(Btn::FlipH)?,
            "rail:flipv" => btn(Btn::FlipV)?,
            "tool:select" => btn(Btn::AnnotTool(Tool::Select))?,
            "tool:pen" => btn(Btn::AnnotTool(Tool::Pen))?,
            "tool:arrow" => btn(Btn::AnnotTool(Tool::Arrow))?,
            "tool:rect" => btn(Btn::AnnotTool(Tool::Rect))?,
            "tool:text" => btn(Btn::AnnotTool(Tool::Text))?,
            "pill:replace" => btn(Btn::MirrorMode(MirrorMode::Replace))?,
            "pill:extend" => btn(Btn::MirrorMode(MirrorMode::Extend))?,
            "pill:apply" => btn(Btn::ModeApply)?,
            "pill:cancel" => btn(Btn::ModeCancel)?,
            "pill:lr" => btn(Btn::MirrorSide(MirrorAxis::Vertical, MirrorDir::Forward))?,
            "pill:rl" => btn(Btn::MirrorSide(MirrorAxis::Vertical, MirrorDir::Reverse))?,
            "pill:tb" => btn(Btn::MirrorSide(MirrorAxis::Horizontal, MirrorDir::Forward))?,
            "pill:bt" => btn(Btn::MirrorSide(MirrorAxis::Horizontal, MirrorDir::Reverse))?,
            "pill:dup" => btn(Btn::RegionDup)?,
            "bar:undo" => btn(Btn::Undo)?,
            "bar:redo" => btn(Btn::Redo)?,
            "bar:save" => btn(Btn::Save)?,
            "bar:copy" => btn(Btn::Copy)?,
            "bar:fit" => btn(Btn::ZoomFit)?,
            "bar:dim" => btn(Btn::DimPill)?,
            "bar:png" => btn(Btn::FmtPng)?,
            "bar:jpg" => btn(Btn::FmtJpg)?,
            "slider" => {
                let sr = l.pill_slider?;
                let (x0, x1) = slider_track(sr, s);
                Rect::new(x0, sr.y0, x1, sr.y1)
            }
            "axis" => {
                let m = self.model.mirror.as_ref()?;
                let (ow, oh) = m.out_size(iw, ih);
                let r = self.model.camera.image_rect(l.well, ow, oh);
                let z = self.model.camera.zoom;
                match (m.axis, m.mode) {
                    (MirrorAxis::Vertical, MirrorMode::Replace) => Rect::new(r.x0 + m.pos as f32 * z, r.y0, r.x0 + m.pos as f32 * z, r.y1),
                    (MirrorAxis::Vertical, MirrorMode::Extend) => Rect::new(r.cx(), r.y0, r.cx(), r.y1),
                    (MirrorAxis::Horizontal, MirrorMode::Replace) => Rect::new(r.x0, r.y0 + m.pos as f32 * z, r.x1, r.y0 + m.pos as f32 * z),
                    (MirrorAxis::Horizontal, MirrorMode::Extend) => Rect::new(r.x0, r.cy(), r.x1, r.cy()),
                }
            }
            "crop" => self.rect_to_screen(l.well, self.model.crop.as_ref()?.rect),
            "region" => self.rect_to_screen(l.well, self.model.region.rect?),
            "patch" => self.rect_to_screen(l.well, self.model.region.patch.as_ref()?.rect),
            "image" => self.model.camera.image_rect(l.well, iw, ih),
            "well" => l.well,
            "pill" => l.pill?,
            "dlg:discard" => l.dialog?.1,
            "dlg:keep" => l.dialog?.2,
            _ => return None,
        })
    }

    /// One line of editor state for the live harness's report.
    pub fn dev_state(&self) -> String {
        let m = &self.model;
        format!(
            "{:?} {}x{} zoom {:.2}{}{}{}{} annots {} undo {} redo {} dpi {}",
            m.tool,
            m.w(),
            m.h(),
            m.camera.zoom,
            if m.mirror.is_some() { " +mirror" } else { "" },
            m.crop.as_ref().map(|c| format!(" +crop {:.1}°", c.angle_deg)).unwrap_or_default(),
            if m.region.rect.is_some() { " +selection" } else { "" },
            if m.region.patch.is_some() { " +patch" } else { "" },
            m.annots.len(),
            m.can_undo(),
            m.can_redo(),
            self.dpi,
        )
    }

    /// Forces a light or dark theme (`None` follows the system again), as a theme change would.
    pub fn dev_set_theme(&mut self, dark: Option<bool>) {
        self.theme = match dark {
            Some(d) => Theme::new(d, None),
            None => Theme::system(),
        };
        self.apply_window_theme();
        self.drawn = None;
        self.invalidate();
    }

    pub fn dev_is_dark(&self) -> bool {
        self.theme.dark
    }
}

#[allow(dead_code)]
fn _keep_duration_used(_: Duration) {}
