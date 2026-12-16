//! Pure state and logic for the Clack Image Editor, independent of Win32/Direct2D drawing:
//! document buffer (`Arc<ImageBuf>`), unified undo/redo stack, viewport zoom/pan camera,
//! active tool and interactive modes (Mirror, Crop/Straighten/Expand, Region Marquee, Resize),
//! and annotation editing state.

use std::sync::Arc;

use crate::annot::{Annot, Handle, Shape, Tool};
use crate::config::UiState;
use crate::gfx::Gfx;
use crate::imageio::{ImageBuf, MirrorAxis, MirrorDir, MirrorMode, MAX_DIM};
use crate::settings::textbox::TextBox;
use crate::theme;
use crate::util::{Color, Pt, Rect};

/// Maximum memory budget for undo pixel snapshots (annotation-only snapshots share `Arc`).
const UNDO_BUDGET_BYTES: usize = 256 * 1024 * 1024;
/// Minimum undo steps always kept regardless of pixel size.
const MIN_UNDO_STEPS: usize = 12;

pub const MIN_ZOOM: f32 = 0.10;
pub const MAX_ZOOM: f32 = 16.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Format {
    Png,
    Jpg,
}

impl Format {
    pub fn id(self) -> &'static str {
        match self {
            Format::Png => "png",
            Format::Jpg => "jpg",
        }
    }
    pub fn from_id(s: &str) -> Format {
        if s == "jpg" {
            Format::Jpg
        } else {
            Format::Png
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum ModeTool {
    Annot(Tool),
    Eyedropper,
    Crop,
    Mirror,
    Region,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum AspectPreset {
    Free,
    Square,
    Wide16x9,
    Std4x3,
    Original,
}

impl AspectPreset {
    pub fn label(self) -> &'static str {
        match self {
            AspectPreset::Free => "Free",
            AspectPreset::Square => "1:1",
            AspectPreset::Wide16x9 => "16:9",
            AspectPreset::Std4x3 => "4:3",
            AspectPreset::Original => "Original",
        }
    }

    pub fn ratio(self, orig_w: u32, orig_h: u32) -> Option<f32> {
        match self {
            AspectPreset::Free => None,
            AspectPreset::Square => Some(1.0),
            AspectPreset::Wide16x9 => Some(16.0 / 9.0),
            AspectPreset::Std4x3 => Some(4.0 / 3.0),
            AspectPreset::Original => Some(orig_w as f32 / orig_h.max(1) as f32),
        }
    }
}

pub const ASPECT_PRESETS: [AspectPreset; 5] = [
    AspectPreset::Free,
    AspectPreset::Square,
    AspectPreset::Wide16x9,
    AspectPreset::Std4x3,
    AspectPreset::Original,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum BgFill {
    Transparent,
    White,
    Black,
}

impl BgFill {
    pub fn color(self) -> Color {
        match self {
            BgFill::Transparent => Color::hexa(0, 0.0),
            BgFill::White => Color::hex(0xFFFFFF),
            BgFill::Black => Color::hex(0x000000),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CropState {
    /// Crop rectangle in image pixel space (may extend past `0..w, 0..h` for outward expand).
    pub rect: Rect,
    /// Straighten rotation in degrees (`-45.0..=45.0`).
    pub angle_deg: f32,
    pub aspect: AspectPreset,
    pub fill: BgFill,
    /// Whether the user has manually dragged the crop handles (disables auto-inscribe on straighten).
    pub custom_rect: bool,
}

impl CropState {
    pub fn new(w: u32, h: u32) -> Self {
        Self {
            rect: Rect::xywh(0.0, 0.0, w as f32, h as f32),
            angle_deg: 0.0,
            aspect: AspectPreset::Free,
            fill: BgFill::Transparent,
            custom_rect: false,
        }
    }

    /// Whether the crop extends outside `0..w, 0..h` or has a non-zero straighten angle.
    pub fn exposes_background(&self, w: u32, h: u32) -> bool {
        self.rect.x0 < 0.0 || self.rect.y0 < 0.0 || self.rect.x1 > w as f32 || self.rect.y1 > h as f32 || self.angle_deg.abs() > 0.01
    }

    pub fn out_size(&self) -> (u32, u32) {
        let r = self.rect.round();
        (r.w().round().clamp(1.0, MAX_DIM as f32) as u32, r.h().round().clamp(1.0, MAX_DIM as f32) as u32)
    }

    /// Sets straighten angle and (unless the user already dragged a custom crop) auto-inscribes
    /// the largest aspect-matched axis-aligned rectangle inside the rotated image.
    pub fn set_angle(&mut self, deg: f32, w: u32, h: u32) {
        self.angle_deg = deg.clamp(-45.0, 45.0);
        if !self.custom_rect {
            self.rect = inscribed_rect(w as f32, h as f32, self.angle_deg);
        }
    }

    /// Applies an aspect ratio preset centered inside the current crop box.
    pub fn set_aspect(&mut self, preset: AspectPreset, orig_w: u32, orig_h: u32) {
        self.aspect = preset;
        let Some(ratio) = preset.ratio(orig_w, orig_h) else { return };
        let c = self.rect.center();
        let (cw, ch) = (self.rect.w().max(2.0), self.rect.h().max(2.0));
        let (nw, nh) = if cw / ch > ratio { (ch * ratio, ch) } else { (cw, cw / ratio) };
        self.rect = Rect::xywh((c.x - nw * 0.5).round(), (c.y - nh * 0.5).round(), nw.round().max(1.0), nh.round().max(1.0));
        self.custom_rect = true;
    }

    /// Resizes `orig` by dragging `handle` by `d`, honouring the active aspect preset (if any)
    /// and clamping output dimensions to `[1..=MAX_DIM]`.
    pub fn resize_from(&mut self, orig: Rect, handle: Handle, d: Pt, orig_w: u32, orig_h: u32) {
        let mut r = orig;
        if matches!(handle, Handle::W | Handle::NW | Handle::SW) {
            r.x0 = (r.x0 + d.x).round();
        }
        if matches!(handle, Handle::E | Handle::NE | Handle::SE) {
            r.x1 = (r.x1 + d.x).round();
        }
        if matches!(handle, Handle::N | Handle::NW | Handle::NE) {
            r.y0 = (r.y0 + d.y).round();
        }
        if matches!(handle, Handle::S | Handle::SW | Handle::SE) {
            r.y1 = (r.y1 + d.y).round();
        }
        // Keep normalized and at least 1x1.
        let mut n = Rect::from_pts(Pt::new(r.x0, r.y0), Pt::new(r.x1, r.y1));
        if n.w() < 1.0 {
            n.x1 = n.x0 + 1.0;
        }
        if n.h() < 1.0 {
            n.y1 = n.y0 + 1.0;
        }
        if let Some(ratio) = self.aspect.ratio(orig_w, orig_h) {
            // Adjust height from width for corner/horizontal drags, or width from height for N/S drags.
            if matches!(handle, Handle::N | Handle::S) {
                let nw = (n.h() * ratio).round().max(1.0);
                let cx = orig.cx();
                n.x0 = (cx - nw * 0.5).round();
                n.x1 = n.x0 + nw;
            } else {
                let nh = (n.w() / ratio).round().max(1.0);
                if matches!(handle, Handle::NW | Handle::NE) {
                    n.y0 = n.y1 - nh;
                } else if matches!(handle, Handle::SW | Handle::SE) {
                    n.y1 = n.y0 + nh;
                } else {
                    let cy = orig.cy();
                    n.y0 = (cy - nh * 0.5).round();
                    n.y1 = n.y0 + nh;
                }
            }
        }
        if n.w() > MAX_DIM as f32 {
            n.x1 = n.x0 + MAX_DIM as f32;
        }
        if n.h() > MAX_DIM as f32 {
            n.y1 = n.y0 + MAX_DIM as f32;
        }
        self.rect = n;
        self.custom_rect = true;
    }
}

/// Largest axis-aligned rectangle of aspect `w/h` inscribed in a `w × h` rectangle rotated by `deg`.
pub fn inscribed_rect(w: f32, h: f32, deg: f32) -> Rect {
    let rad = deg.abs().to_radians();
    if rad < 1e-4 {
        return Rect::xywh(0.0, 0.0, w, h);
    }
    let (s, c) = rad.sin_cos();
    // Exact scale factor k such that (k*w, k*h) fits inside the rotated box.
    let k = (1.0 / (c + s * (w / h.max(1.0)))).min(1.0 / (c + s * (h / w.max(1.0))));
    let nw = (w * k).floor().max(1.0);
    let nh = (h * k).floor().max(1.0);
    Rect::xywh(((w - nw) * 0.5).round(), ((h - nh) * 0.5).round(), nw, nh)
}

#[derive(Clone, Debug)]
pub struct MirrorState {
    pub axis: MirrorAxis,
    /// Split coordinate along the active axis (`0..=w` or `0..=h`).
    pub pos: i32,
    pub dir: MirrorDir,
    pub mode: MirrorMode,
    /// True when snapped to exact 50% center.
    pub snapped: bool,
}

impl MirrorState {
    pub fn new(w: u32, _h: u32) -> Self {
        Self {
            axis: MirrorAxis::Vertical,
            pos: (w / 2) as i32,
            dir: MirrorDir::Forward,
            mode: MirrorMode::Replace,
            snapped: true,
        }
    }

    pub fn set_axis(&mut self, axis: MirrorAxis, w: u32, h: u32) {
        if self.axis != axis {
            self.axis = axis;
            self.pos = match axis {
                MirrorAxis::Vertical => (w / 2) as i32,
                MirrorAxis::Horizontal => (h / 2) as i32,
            };
            self.snapped = true;
        }
    }

    pub fn set_pos(&mut self, raw: f32, w: u32, h: u32, snap_tol_img: f32, allow_snap: bool) {
        let max = match self.axis {
            MirrorAxis::Vertical => w as i32,
            MirrorAxis::Horizontal => h as i32,
        };
        let center = max as f32 * 0.5;
        let min_p = if self.mode == MirrorMode::Extend { 1 } else { 0 };
        let max_p = max;
        if allow_snap && (raw - center).abs() <= snap_tol_img {
            self.pos = (max / 2).clamp(min_p, max_p);
            self.snapped = true;
        } else {
            self.pos = (raw.round() as i32).clamp(min_p, max_p);
            self.snapped = self.pos == max / 2;
        }
    }

    pub fn out_size(&self, w: u32, h: u32) -> (u32, u32) {
        match (self.axis, self.mode) {
            (_, MirrorMode::Replace) => (w, h),
            (MirrorAxis::Vertical, MirrorMode::Extend) => {
                let sw = match self.dir {
                    MirrorDir::Forward => self.pos.clamp(1, w as i32) as u32,
                    MirrorDir::Reverse => (w as i32 - self.pos).clamp(1, w as i32) as u32,
                };
                ((sw * 2).min(MAX_DIM), h)
            }
            (MirrorAxis::Horizontal, MirrorMode::Extend) => {
                let sh = match self.dir {
                    MirrorDir::Forward => self.pos.clamp(1, h as i32) as u32,
                    MirrorDir::Reverse => (h as i32 - self.pos).clamp(1, h as i32) as u32,
                };
                (w, (sh * 2).min(MAX_DIM))
            }
        }
    }
}

#[derive(Clone)]
pub struct FloatingPatch {
    pub pixels: Arc<ImageBuf>,
    pub rect: Rect,
    /// Base image with the lifted pixels cleared (None when duplicated or pasted).
    pub lifted_base: Option<Arc<ImageBuf>>,
    /// Annotations that existed before baking/lifting (for clean Esc cancel).
    pub orig_annots: Vec<Annot>,
    pub orig_image: Arc<ImageBuf>,
    /// Bumped whenever `pixels` changes so the window re-uploads the patch GPU bitmap.
    pub version: u64,
}

#[derive(Clone)]
pub struct RegionState {
    /// Active selection rectangle (image space).
    pub rect: Option<Rect>,
    /// Floating pixel patch once lifted, duplicated, or pasted.
    pub patch: Option<FloatingPatch>,
    pub fill: BgFill,
}

impl Default for RegionState {
    fn default() -> Self {
        Self { rect: None, patch: None, fill: BgFill::Transparent }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ResizeField {
    Width,
    Height,
}

#[derive(Clone, Debug)]
pub struct ResizePopover {
    pub w_box: TextBox,
    pub h_box: TextBox,
    pub lock_aspect: bool,
    pub focused: ResizeField,
    orig_w: u32,
    orig_h: u32,
}

impl ResizePopover {
    pub fn open(w: u32, h: u32) -> Self {
        Self {
            w_box: TextBox::new(&w.to_string(), 5, Some(|c| c.is_ascii_digit())),
            h_box: TextBox::new(&h.to_string(), 5, Some(|c| c.is_ascii_digit())),
            lock_aspect: true,
            focused: ResizeField::Width,
            orig_w: w.max(1),
            orig_h: h.max(1),
        }
    }

    pub fn active_box_mut(&mut self) -> &mut TextBox {
        match self.focused {
            ResizeField::Width => &mut self.w_box,
            ResizeField::Height => &mut self.h_box,
        }
    }

    pub fn sync_locked(&mut self) {
        if !self.lock_aspect {
            return;
        }
        match self.focused {
            ResizeField::Width => {
                if let Ok(w) = self.w_box.text().parse::<u32>() {
                    if w > 0 {
                        let h = ((w as f64 * self.orig_h as f64) / self.orig_w as f64).round().clamp(1.0, MAX_DIM as f64) as u32;
                        self.h_box.set_text(&h.to_string());
                    }
                }
            }
            ResizeField::Height => {
                if let Ok(h) = self.h_box.text().parse::<u32>() {
                    if h > 0 {
                        let w = ((h as f64 * self.orig_w as f64) / self.orig_h as f64).round().clamp(1.0, MAX_DIM as f64) as u32;
                        self.w_box.set_text(&w.to_string());
                    }
                }
            }
        }
    }

    pub fn set_percent(&mut self, pct: u32) {
        let nw = ((self.orig_w as f64 * pct as f64) / 100.0).round().clamp(1.0, MAX_DIM as f64) as u32;
        let nh = ((self.orig_h as f64 * pct as f64) / 100.0).round().clamp(1.0, MAX_DIM as f64) as u32;
        self.w_box.set_text(&nw.to_string());
        self.h_box.set_text(&nh.to_string());
    }

    pub fn target_size(&self) -> Option<(u32, u32)> {
        let w = self.w_box.text().parse::<u32>().ok()?;
        let h = self.h_box.text().parse::<u32>().ok()?;
        if w == 0 || h == 0 {
            return None;
        }
        Some((w.min(MAX_DIM), h.min(MAX_DIM)))
    }
}

/// Viewport camera mapping image pixel coordinates ↔ window client coordinates.
#[derive(Clone, Copy, Debug)]
pub struct Camera {
    pub zoom: f32,
    /// Offset of the image center from the canvas well center, in screen pixels.
    pub pan: Pt,
    /// Auto-fits whenever the window resizes.
    pub fit_mode: bool,
}

impl Default for Camera {
    fn default() -> Self {
        Self { zoom: 1.0, pan: Pt::default(), fit_mode: true }
    }
}

impl Camera {
    /// Image rectangle in window client coordinates for an image of size `(iw, ih)`.
    pub fn image_rect(&self, well: Rect, iw: u32, ih: u32) -> Rect {
        let dw = iw as f32 * self.zoom;
        let dh = ih as f32 * self.zoom;
        let cx = well.cx() + self.pan.x;
        let cy = well.cy() + self.pan.y;
        let x0 = (cx - dw * 0.5).round();
        let y0 = (cy - dh * 0.5).round();
        Rect::xywh(x0, y0, dw, dh)
    }

    pub fn img_to_screen(&self, well: Rect, iw: u32, ih: u32, p: Pt) -> Pt {
        let r = self.image_rect(well, iw, ih);
        Pt::new(r.x0 + p.x * self.zoom, r.y0 + p.y * self.zoom)
    }

    pub fn screen_to_img(&self, well: Rect, iw: u32, ih: u32, p: Pt) -> Pt {
        let r = self.image_rect(well, iw, ih);
        Pt::new((p.x - r.x0) / self.zoom, (p.y - r.y0) / self.zoom)
    }

    /// Fits the image inside `well` with comfortable padding (`cap_at_one`: never upscale past 100%).
    pub fn fit(&mut self, well: Rect, iw: u32, ih: u32, pad: f32, cap_at_one: bool) {
        let avail_w = (well.w() - pad * 2.0).max(32.0);
        let avail_h = (well.h() - pad * 2.0).max(32.0);
        let max_z = if cap_at_one { 1.0 } else { 4.0 };
        self.zoom = (avail_w / iw.max(1) as f32).min(avail_h / ih.max(1) as f32).clamp(MIN_ZOOM, max_z);
        self.pan = Pt::default();
        self.fit_mode = true;
    }

    pub fn set_100(&mut self) {
        self.zoom = 1.0;
        self.pan = Pt::default();
        self.fit_mode = false;
    }

    /// Zooms by `factor` keeping the image pixel under `anchor` (screen coords) stationary.
    pub fn zoom_at(&mut self, well: Rect, iw: u32, ih: u32, anchor: Pt, factor: f32) {
        let img_pt = self.screen_to_img(well, iw, ih, anchor);
        let new_zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        // Snap gently to exact 100% when crossing close to it.
        self.zoom = if (new_zoom - 1.0).abs() < 0.035 && (self.zoom - 1.0).abs() >= 0.035 { 1.0 } else { new_zoom };
        // Solve for `pan` so `img_pt` stays at `anchor`.
        let dx_from_center = (img_pt.x - iw as f32 * 0.5) * self.zoom;
        let dy_from_center = (img_pt.y - ih as f32 * 0.5) * self.zoom;
        self.pan = Pt::new(anchor.x - well.cx() - dx_from_center, anchor.y - well.cy() - dy_from_center);
        self.fit_mode = false;
    }
}

#[derive(Clone)]
pub struct Snapshot {
    pub image: Arc<ImageBuf>,
    pub annots: Vec<Annot>,
}

pub struct Model {
    pub image: Arc<ImageBuf>,
    pub image_version: u64,
    pub annots: Vec<Annot>,
    pub annot_version: u64,
    history: Vec<Snapshot>,
    future: Vec<Snapshot>,
    pub tool: ModeTool,
    /// Previous non-eyedropper tool, restored after picking a color.
    pub prev_tool: ModeTool,
    /// Active stroke/text color (independent of palette so Eyedropper never overwrites a swatch).
    pub color: Color,
    /// Which of the 8 preset swatches matches `color`, if any.
    pub palette_idx: Option<usize>,
    pub size: usize,
    pub selected: Option<usize>,
    pub format: Format,
    pub camera: Camera,
    pub crop: Option<CropState>,
    pub mirror: Option<MirrorState>,
    pub region: RegionState,
    pub resize: Option<ResizePopover>,
    /// True whenever there are edits since open (or a fresh unsaved snip).
    pub dirty: bool,
    patch_seq: u64,
}

impl Model {
    pub fn new(image: ImageBuf, annots: Vec<Annot>, ui: &UiState, unsaved_snip: bool) -> Self {
        let color_idx = ui.color.min(theme::PALETTE.len() - 1);
        let init_tool = match Tool::from_id(&ui.tool) {
            Tool::Crop => Tool::Select,
            t => t,
        };
        Self {
            image: Arc::new(image),
            image_version: 1,
            annots,
            annot_version: 1,
            history: Vec::new(),
            future: Vec::new(),
            tool: ModeTool::Annot(init_tool),
            prev_tool: ModeTool::Annot(init_tool),
            color: theme::palette(color_idx),
            palette_idx: Some(color_idx),
            size: ui.size.min(2),
            selected: None,
            format: Format::from_id(&ui.img_format),
            camera: Camera::default(),
            crop: None,
            mirror: None,
            region: RegionState::default(),
            resize: None,
            dirty: unsaved_snip,
            patch_seq: 1,
        }
    }

    pub fn w(&self) -> u32 {
        self.image.w
    }

    pub fn h(&self) -> u32 {
        self.image.h
    }

    /// A floating patch is the pending step: undo puts it back, redo waits until it lands.
    pub fn can_undo(&self) -> bool {
        !self.history.is_empty() || self.region.patch.is_some()
    }

    pub fn can_redo(&self) -> bool {
        !self.future.is_empty() && self.region.patch.is_none()
    }

    pub fn next_patch_version(&mut self) -> u64 {
        self.patch_seq += 1;
        self.patch_seq
    }

    pub fn store_prefs(&self, ui: &mut UiState) {
        ui.img_format = self.format.id().into();
        if let Some(i) = self.palette_idx {
            ui.color = i;
        }
        ui.size = self.size;
    }

    pub fn set_palette_color(&mut self, i: usize) {
        let i = i.min(theme::PALETTE.len() - 1);
        self.palette_idx = Some(i);
        self.color = theme::palette(i);
    }

    pub fn set_custom_color(&mut self, c: Color) {
        self.color = c;
        self.palette_idx = (0..theme::PALETTE.len()).find(|&k| theme::palette(k) == c);
    }

    pub fn next_counter(&self) -> u32 {
        self.annots
            .iter()
            .filter_map(|a| match a.shape {
                Shape::Counter { n, .. } => Some(n),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            + 1
    }

    /// Saves a snapshot to undo history, trimming oldest pixel snapshots beyond memory budget.
    pub fn push_snapshot(&mut self, snap: Snapshot) {
        self.history.push(snap);
        self.future.clear();
        self.dirty = true;
        self.trim_history();
    }

    pub fn push_current(&mut self) {
        let snap = Snapshot { image: self.image.clone(), annots: self.annots.clone() };
        self.push_snapshot(snap);
    }

    fn trim_history(&mut self) {
        // Count unique Arc<ImageBuf> byte allocations so annotation-only snapshots cost 0 bytes.
        let mut total = self.image.byte_len();
        let mut seen = vec![Arc::as_ptr(&self.image)];
        let mut keep_from = 0;
        for (idx, snap) in self.history.iter().enumerate().rev() {
            let ptr = Arc::as_ptr(&snap.image);
            if !seen.contains(&ptr) {
                seen.push(ptr);
                total += snap.image.byte_len();
            }
            let kept = self.history.len() - idx;
            if total > UNDO_BUDGET_BYTES && kept > MIN_UNDO_STEPS {
                keep_from = idx + 1;
                break;
            }
        }
        if keep_from > 0 {
            self.history.drain(..keep_from);
        }
    }

    pub fn undo(&mut self) -> bool {
        // The lift / paste never pushed history (its pre-state lives in the patch), so undoing
        // it means putting the patch back rather than popping the step before it.
        if self.cancel_patch() {
            self.region.rect = None;
            return true;
        }
        let Some(prev) = self.history.pop() else { return false };
        let img_changed = !Arc::ptr_eq(&self.image, &prev.image);
        let cur = Snapshot {
            image: std::mem::replace(&mut self.image, prev.image),
            annots: std::mem::replace(&mut self.annots, prev.annots),
        };
        self.future.push(cur);
        self.selected = None;
        self.drop_image_modes();
        self.annot_version += 1;
        if img_changed {
            self.image_version += 1;
        }
        self.dirty = true;
        true
    }

    pub fn redo(&mut self) -> bool {
        if self.region.patch.is_some() {
            return false;
        }
        let Some(next) = self.future.pop() else { return false };
        let img_changed = !Arc::ptr_eq(&self.image, &next.image);
        let cur = Snapshot {
            image: std::mem::replace(&mut self.image, next.image),
            annots: std::mem::replace(&mut self.annots, next.annots),
        };
        self.history.push(cur);
        self.selected = None;
        self.drop_image_modes();
        self.annot_version += 1;
        if img_changed {
            self.image_version += 1;
        }
        self.dirty = true;
        true
    }

    /// Undo / redo swap the document under any open Crop / Mirror / Region state, so it goes,
    /// and a Crop or Mirror tool with nothing left to show falls back to Select.
    fn drop_image_modes(&mut self) {
        self.crop = None;
        self.mirror = None;
        let fill = self.region.fill;
        self.region = RegionState { fill, ..RegionState::default() };
        if matches!(self.tool, ModeTool::Crop | ModeTool::Mirror) {
            self.tool = ModeTool::Annot(Tool::Select);
        }
    }

    // ------------------------------------------------------------------ whole-image transforms

    pub fn flip_h(&mut self, g: Option<&Gfx>) {
        self.push_current();
        let w = self.w() as f32;
        self.image = Arc::new(self.image.flip_h());
        for a in &mut self.annots {
            a.flip_h(w, g);
        }
        self.selected = None;
        self.image_version += 1;
        self.annot_version += 1;
    }

    pub fn flip_v(&mut self, g: Option<&Gfx>) {
        self.push_current();
        let h = self.h() as f32;
        self.image = Arc::new(self.image.flip_v());
        for a in &mut self.annots {
            a.flip_v(h, g);
        }
        self.selected = None;
        self.image_version += 1;
        self.annot_version += 1;
    }

    pub fn rotate_cw(&mut self, g: Option<&Gfx>) {
        self.push_current();
        let (w, h) = (self.w() as f32, self.h() as f32);
        self.image = Arc::new(self.image.rotate_cw());
        for a in &mut self.annots {
            a.rotate_cw(w, h, g);
        }
        self.selected = None;
        self.image_version += 1;
        self.annot_version += 1;
    }

    pub fn rotate_ccw(&mut self, g: Option<&Gfx>) {
        self.push_current();
        let (w, h) = (self.w() as f32, self.h() as f32);
        self.image = Arc::new(self.image.rotate_ccw());
        for a in &mut self.annots {
            a.rotate_ccw(w, h, g);
        }
        self.selected = None;
        self.image_version += 1;
        self.annot_version += 1;
    }

    /// Commits a resized bitmap (either GPU cubic or CPU bilinear) and scales live annotations.
    pub fn apply_resized(&mut self, resized: ImageBuf) {
        if resized.w == self.w() && resized.h == self.h() {
            return;
        }
        self.push_current();
        let sx = resized.w as f32 / self.w().max(1) as f32;
        let sy = resized.h as f32 / self.h().max(1) as f32;
        self.image = Arc::new(resized);
        for a in &mut self.annots {
            a.scale_by(sx, sy);
        }
        self.selected = None;
        self.image_version += 1;
        self.annot_version += 1;
    }

    /// Applies an axis-aligned crop / outward expand (angle == 0), keeping live annotations translated.
    pub fn apply_axis_crop(&mut self, crop: &CropState) {
        let r = crop.rect.round();
        let (x0, y0, x1, y1) = (r.x0 as i32, r.y0 as i32, r.x1 as i32, r.y1 as i32);
        if x0 == 0 && y0 == 0 && x1 == self.w() as i32 && y1 == self.h() as i32 {
            return;
        }
        self.push_current();
        self.image = Arc::new(self.image.crop_or_expand(x0, y0, x1, y1, crop.fill.color()));
        let shift = Pt::new(-x0 as f32, -y0 as f32);
        for a in &mut self.annots {
            a.translate(shift);
        }
        self.selected = None;
        self.image_version += 1;
        self.annot_version += 1;
    }

    /// Replaces the document with a freshly baked pixel buffer (used after Mirror, Straighten,
    /// or Region stamp when annotations were flattened into the base image).
    pub fn commit_baked(&mut self, baked: ImageBuf, before: Snapshot) {
        self.push_snapshot(before);
        self.image = Arc::new(baked);
        self.annots.clear();
        self.selected = None;
        self.image_version += 1;
        self.annot_version += 1;
    }

    /// Replaces the pixels as one undo step and keeps annotations live (region clear / stamp).
    pub fn commit_pixels(&mut self, pixels: ImageBuf, before: Snapshot) {
        self.push_snapshot(before);
        self.image = Arc::new(pixels);
        self.selected = None;
        self.image_version += 1;
    }

    /// Commits a split-mirror operation directly on `base` (already including any baked annotations).
    pub fn apply_mirror_on(&mut self, base: &ImageBuf, m: &MirrorState, before: Snapshot) {
        let out = base.split_mirror(m.axis, m.pos, m.dir, m.mode);
        self.commit_baked(out, before);
    }

    // ------------------------------------------------------------------ region marquee helpers

    /// Lifts or duplicates the selected pixels into a floating patch. Annotations are a live
    /// layer above the pixels and stay where they are.
    pub fn lift_region(&mut self, duplicate: bool) -> bool {
        let Some(sel) = self.region.rect else { return false };
        let r = sel.round();
        let img_bounds = Rect::xywh(0.0, 0.0, self.w() as f32, self.h() as f32);
        let Some(clipped) = r.intersect(&img_bounds) else { return false };
        let (x, y) = (clipped.x0 as i32, clipped.y0 as i32);
        let (rw, rh) = (clipped.w() as u32, clipped.h() as u32);
        if rw == 0 || rh == 0 {
            return false;
        }
        let patch_px = Arc::new(self.image.extract_region(x, y, rw, rh));
        let orig_image = self.image.clone();
        let orig_annots = self.annots.clone();
        let lifted_base = if duplicate {
            None
        } else {
            Some(Arc::new(self.image.clear_region(x, y, rw, rh, self.region.fill.color())))
        };
        let ver = self.next_patch_version();
        if let Some(lb) = &lifted_base {
            self.image = lb.clone();
            self.image_version += 1;
        }
        // A new edit branch: what was undone can no longer be redone on top of it.
        self.future.clear();
        self.selected = None;
        self.region.patch = Some(FloatingPatch {
            pixels: patch_px,
            rect: clipped,
            lifted_base,
            orig_annots,
            orig_image,
            version: ver,
        });
        true
    }

    /// Inserts an external pasted image as a centered floating patch in Region mode, under the
    /// live annotations.
    pub fn paste_patch(&mut self, patch_img: ImageBuf) {
        let orig_image = self.image.clone();
        let orig_annots = self.annots.clone();
        let pw = patch_img.w as f32;
        let ph = patch_img.h as f32;
        let x0 = ((self.w() as f32 - pw) * 0.5).round();
        let y0 = ((self.h() as f32 - ph) * 0.5).round();
        let rect = Rect::xywh(x0, y0, pw, ph);
        let ver = self.next_patch_version();
        self.future.clear();
        self.tool = ModeTool::Region;
        self.crop = None;
        self.mirror = None;
        self.selected = None;
        self.region.rect = Some(rect);
        self.region.patch = Some(FloatingPatch {
            pixels: Arc::new(patch_img),
            rect,
            lifted_base: None,
            orig_annots,
            orig_image,
            version: ver,
        });
    }

    /// Transforms the active floating patch (flip H/V, rotate 90° CW/CCW).
    pub fn transform_patch(&mut self, op: PatchOp) -> bool {
        let ver = self.next_patch_version();
        let Some(p) = &mut self.region.patch else { return false };
        let next = match op {
            PatchOp::FlipH => p.pixels.flip_h(),
            PatchOp::FlipV => p.pixels.flip_v(),
            PatchOp::RotateCw => p.pixels.rotate_cw(),
            PatchOp::RotateCcw => p.pixels.rotate_ccw(),
        };
        if matches!(op, PatchOp::RotateCw | PatchOp::RotateCcw) {
            let c = p.rect.center();
            let (nw, nh) = (p.rect.h(), p.rect.w());
            p.rect = Rect::xywh((c.x - nw * 0.5).round(), (c.y - nh * 0.5).round(), nw, nh);
            self.region.rect = Some(p.rect);
        }
        p.pixels = Arc::new(next);
        p.version = ver;
        true
    }

    /// Stamps the active floating patch onto `self.image` as a single undoable step.
    pub fn stamp_patch(&mut self) -> bool {
        let Some(p) = self.region.patch.take() else { return false };
        let r = p.rect.round();
        let dw = r.w().round().max(1.0) as u32;
        let dh = r.h().round().max(1.0) as u32;
        let stamped = self.image.stamp_over(&p.pixels, r.x0 as i32, r.y0 as i32, dw, dh);
        let before = Snapshot { image: p.orig_image, annots: p.orig_annots };
        self.region.rect = None;
        self.commit_pixels(stamped, before);
        true
    }

    /// Clears the selected pixels to the region fill as one undo step; annotations stay live.
    pub fn clear_selection(&mut self) -> bool {
        let Some(r) = self.region.rect.take() else { return false };
        let r = r.round();
        let (w, h) = (r.w() as u32, r.h() as u32);
        if w == 0 || h == 0 {
            return false;
        }
        let cleared = self.image.clear_region(r.x0 as i32, r.y0 as i32, w, h, self.region.fill.color());
        let before = Snapshot { image: self.image.clone(), annots: self.annots.clone() };
        self.commit_pixels(cleared, before);
        true
    }

    /// Cancels an active floating patch and restores the exact pre-lift image and annotations.
    pub fn cancel_patch(&mut self) -> bool {
        let Some(p) = self.region.patch.take() else { return false };
        self.image = p.orig_image;
        self.annots = p.orig_annots;
        self.region.rect = None;
        self.image_version += 1;
        self.annot_version += 1;
        true
    }

    /// Moves the active floating patch by `(dx, dy)` with optional magnetic snapping to canvas edges/center.
    pub fn move_patch(&mut self, orig: Rect, dx: f32, dy: f32, snap_tol: f32, allow_snap: bool) {
        let (cw, ch) = (self.w() as f32, self.h() as f32);
        let Some(p) = &mut self.region.patch else { return };
        let mut x0 = (orig.x0 + dx).round();
        let mut y0 = (orig.y0 + dy).round();
        let (pw, ph) = (orig.w(), orig.h());
        if allow_snap {
            // Snap left edge to 0 or center, right edge to cw or center, center to cw/2.
            for (cur, target) in [
                (x0, 0.0),
                (x0, cw * 0.5),
                (x0 + pw, cw),
                (x0 + pw, cw * 0.5),
                (x0 + pw * 0.5, cw * 0.5),
            ] {
                if (cur - target).abs() <= snap_tol {
                    x0 += target - cur;
                    break;
                }
            }
            for (cur, target) in [
                (y0, 0.0),
                (y0, ch * 0.5),
                (y0 + ph, ch),
                (y0 + ph, ch * 0.5),
                (y0 + ph * 0.5, ch * 0.5),
            ] {
                if (cur - target).abs() <= snap_tol {
                    y0 += target - cur;
                    break;
                }
            }
        }
        p.rect = Rect::xywh(x0.round(), y0.round(), pw, ph);
        self.region.rect = Some(p.rect);
    }

    /// Resizes the active floating patch from `orig` by dragging `handle` (`shift` locks aspect).
    pub fn resize_patch(&mut self, orig: Rect, handle: Handle, d: Pt, shift: bool) {
        let Some(p) = &mut self.region.patch else { return };
        let mut r = orig;
        if matches!(handle, Handle::W | Handle::NW | Handle::SW) {
            r.x0 += d.x;
        }
        if matches!(handle, Handle::E | Handle::NE | Handle::SE) {
            r.x1 += d.x;
        }
        if matches!(handle, Handle::N | Handle::NW | Handle::NE) {
            r.y0 += d.y;
        }
        if matches!(handle, Handle::S | Handle::SW | Handle::SE) {
            r.y1 += d.y;
        }
        let mut n = Rect::from_pts(Pt::new(r.x0.round(), r.y0.round()), Pt::new(r.x1.round(), r.y1.round()));
        if n.w() < 2.0 {
            n.x1 = n.x0 + 2.0;
        }
        if n.h() < 2.0 {
            n.y1 = n.y0 + 2.0;
        }
        if shift && orig.h() > 0.0 {
            let ratio = orig.w() / orig.h();
            let nh = (n.w() / ratio).round().max(2.0);
            if matches!(handle, Handle::NW | Handle::NE | Handle::N) {
                n.y0 = n.y1 - nh;
            } else {
                n.y1 = n.y0 + nh;
            }
        }
        p.rect = n;
        self.region.rect = Some(n);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum PatchOp {
    FlipH,
    FlipV,
    RotateCw,
    RotateCcw,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(w: u32, h: u32) -> ImageBuf {
        let mut px = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let o = ((y * w + x) * 4) as usize;
                px[o] = (x % 256) as u8;
                px[o + 1] = (y % 256) as u8;
                px[o + 2] = 180;
                px[o + 3] = 255;
            }
        }
        ImageBuf { w, h, pixels: px }
    }

    #[test]
    fn camera_zoom_keeps_anchor_pixel_stationary() {
        let well = Rect::xywh(50.0, 50.0, 800.0, 600.0);
        let mut cam = Camera::default();
        cam.fit(well, 1000, 500, 20.0, true);
        let anchor = Pt::new(310.0, 290.0);
        let before = cam.screen_to_img(well, 1000, 500, anchor);
        cam.zoom_at(well, 1000, 500, anchor, 1.5);
        let after = cam.screen_to_img(well, 1000, 500, anchor);
        assert!((before.x - after.x).abs() < 1.5, "x drifted: {before:?} -> {after:?}");
        assert!((before.y - after.y).abs() < 1.5, "y drifted: {before:?} -> {after:?}");
    }

    #[test]
    fn rotate_flip_and_undo_preserve_annotations() {
        let arrow = Annot::new(Shape::Arrow(Pt::new(10.0, 20.0), Pt::new(50.0, 30.0)), Color::hex(0xFF0000), 4.0);
        let mut m = Model::new(sample(100, 60), vec![arrow.clone()], &UiState::default(), true);
        m.rotate_cw(None);
        assert_eq!((m.w(), m.h()), (60, 100));
        assert_eq!(m.annots.len(), 1);
        m.flip_h(None);
        assert!(m.undo());
        assert!(m.undo());
        assert_eq!((m.w(), m.h()), (100, 60));
        assert_eq!(m.annots[0].summary(), arrow.summary());
        assert!(m.redo());
        assert_eq!((m.w(), m.h()), (60, 100));
    }

    #[test]
    fn mirror_extend_and_undo() {
        let mut m = Model::new(sample(80, 40), Vec::new(), &UiState::default(), true);
        let mut ms = MirrorState::new(80, 40);
        ms.mode = MirrorMode::Extend;
        ms.set_pos(30.0, 80, 40, 4.0, false);
        assert_eq!(ms.out_size(80, 40), (60, 40));
        let before = Snapshot { image: m.image.clone(), annots: m.annots.clone() };
        let base = m.image.clone();
        m.apply_mirror_on(&base, &ms, before);
        assert_eq!((m.w(), m.h()), (60, 40));
        assert!(m.undo());
        assert_eq!((m.w(), m.h()), (80, 40));
    }

    #[test]
    fn region_duplicate_flip_and_stamp() {
        let mut m = Model::new(sample(40, 20), Vec::new(), &UiState::default(), true);
        m.region.rect = Some(Rect::xywh(0.0, 0.0, 20.0, 20.0));
        assert!(m.lift_region(true));
        assert!(m.transform_patch(PatchOp::FlipH));
        let orig = m.region.patch.as_ref().unwrap().rect;
        m.move_patch(orig, 20.0, 0.0, 4.0, true);
        assert_eq!(m.region.patch.as_ref().unwrap().rect.x0, 20.0);
        assert!(m.stamp_patch());
        // Pixel at x=39 should now mirror x=0 (B channel = 0).
        let (_, _, b, a) = m.image.pixel_straight(39, 0);
        assert_eq!((b, a), (0, 255));
        assert!(m.undo());
        let (_, _, b_orig, _) = m.image.pixel_straight(39, 0);
        assert_eq!(b_orig, 39);
    }

    #[test]
    fn region_lift_paste_and_clear_keep_annotations_live() {
        let arrow = Annot::new(Shape::Arrow(Pt::new(2.0, 2.0), Pt::new(30.0, 10.0)), Color::hex(0xFF0000), 4.0);
        let mut m = Model::new(sample(40, 20), vec![arrow.clone()], &UiState::default(), true);
        m.region.rect = Some(Rect::xywh(0.0, 0.0, 10.0, 10.0));
        assert!(m.lift_region(false));
        assert_eq!(m.annots.len(), 1);
        assert!(m.stamp_patch());
        assert_eq!(m.annots[0].summary(), arrow.summary());

        m.paste_patch(sample(8, 8));
        assert_eq!(m.annots.len(), 1);
        assert!(m.stamp_patch());

        m.region.rect = Some(Rect::xywh(20.0, 0.0, 10.0, 10.0));
        assert!(m.clear_selection());
        assert_eq!(m.annots.len(), 1);
        assert_eq!(m.image.pixel_straight(25, 5).3, 0);
    }

    #[test]
    fn undo_while_patch_floats_puts_it_back() {
        let mut m = Model::new(sample(40, 20), Vec::new(), &UiState::default(), true);
        m.flip_h(None);
        let flipped = m.image.clone();
        m.region.rect = Some(Rect::xywh(0.0, 0.0, 10.0, 10.0));
        assert!(m.lift_region(false));
        assert!(m.can_undo());
        assert!(!m.can_redo());
        assert!(m.undo());
        // Back to the flipped image, not the step before it, and nothing half-done to redo.
        assert!(Arc::ptr_eq(&m.image, &flipped));
        assert!(m.region.patch.is_none() && m.region.rect.is_none());
        assert!(!m.can_redo());
        assert!(m.undo());
        assert!(!Arc::ptr_eq(&m.image, &flipped));
        assert!(m.redo());
        assert!(Arc::ptr_eq(&m.image, &flipped));
    }

    #[test]
    fn crop_inscribed_rect_shrinks_cleanly() {
        let r0 = inscribed_rect(1000.0, 500.0, 0.0);
        assert_eq!((r0.w(), r0.h()), (1000.0, 500.0));
        let r15 = inscribed_rect(1000.0, 500.0, 15.0);
        assert!(r15.w() < 1000.0 && r15.h() < 500.0);
        assert!((r15.cx() - 500.0).abs() <= 1.0);
        assert!((r15.cy() - 250.0).abs() <= 1.0);
    }

    #[test]
    fn resize_popover_locks_aspect() {
        let mut rp = ResizePopover::open(1000, 500);
        rp.w_box.set_text("500");
        rp.focused = ResizeField::Width;
        rp.sync_locked();
        assert_eq!(rp.target_size(), Some((500, 250)));
        rp.set_percent(200);
        assert_eq!(rp.target_size(), Some((2000, 1000)));
    }

    #[test]
    fn eyedropper_custom_color_leaves_palette_intact() {
        let mut m = Model::new(sample(16, 16), Vec::new(), &UiState::default(), true);
        let custom = Color::hex(0x123456);
        m.set_custom_color(custom);
        assert_eq!(m.color, custom);
        assert_eq!(m.palette_idx, None);
        m.set_palette_color(2);
        assert_eq!(m.palette_idx, Some(2));
        assert_eq!(m.color, theme::palette(2));
    }

    #[test]
    fn outward_crop_translates_live_annotations() {
        let rect_a = Annot::new(Shape::Rect(Pt::new(10.0, 10.0), Pt::new(30.0, 20.0)), Color::hex(0xFF0000), 2.0);
        let mut m = Model::new(sample(40, 30), vec![rect_a], &UiState::default(), true);
        let mut c = CropState::new(40, 30);
        c.rect = Rect::new(-10.0, -5.0, 50.0, 35.0);
        m.apply_axis_crop(&c);
        assert_eq!((m.w(), m.h()), (60, 40));
        let Shape::Rect(a, b) = m.annots[0].shape else { panic!() };
        assert_eq!((a, b), (Pt::new(20.0, 15.0), Pt::new(40.0, 25.0)));
    }
}
