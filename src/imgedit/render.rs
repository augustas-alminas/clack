//! Layout and Direct2D rendering for the Image Editor window: top annotation bar, 52 px left
//! image rail (canvas modes, whole-image rotate / flip), dark canvas well with GPU checkerboard / pixel grid / live Mirror & Crop /
//! Region previews / live annotations / eyedropper loupe, contextual floating pill, Style &
//! Resize popovers, bottom bar, tooltips, and discard confirmation dialog.

use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::DWRITE_HIT_TEST_METRICS;
use windows_numerics::{Matrix3x2, Vector2};

use crate::annot::{grips, Shape, Tool, TOOLS};
use crate::gfx::{Align, Gfx, W_MEDIUM, W_REGULAR, W_SEMIBOLD};
use crate::icons::Icon;
use crate::imageio::{MirrorAxis, MirrorDir, MirrorMode};
use crate::settings::fluent::{self, State, Theme};
use crate::theme as ov_theme;
use crate::util::{Color, Pt, Rect};

use super::model::{BgFill, Format, MirrorState, ModeTool, PatchOp, ResizeField, ASPECT_PRESETS};
use super::{Btn, Drag, ImageEditor, Popover};

pub(super) const TOP_H: f32 = 48.0;
pub(super) const RAIL_W: f32 = 52.0;
pub(super) const BOT_H: f32 = 68.0;
/// Straighten slider in the Crop bar: whole width, inset before the track, label after it.
const SLIDER_W: f32 = 140.0;
const SLIDER_INSET: f32 = 8.0;
const SLIDER_LABEL: f32 = 40.0;

/// Left and right end of the straighten slider's track (−45° … 45°) inside its control rect.
pub(super) fn slider_track(r: Rect, s: f32) -> (f32, f32) {
    (r.x0 + SLIDER_INSET * s, r.x1 - SLIDER_LABEL * s)
}

pub(super) struct Layout {
    pub bottom_bar: Rect,
    pub well: Rect,
    pub items: Vec<(Btn, Rect)>,
    pub seps: Vec<(Pt, Pt)>,
    pub fmt_track: Rect,
    pub pill: Option<Rect>,
    pub pill_items: Vec<(Btn, Rect)>,
    pub pill_slider: Option<Rect>,
    /// Frames of the segmented choices inside the pill (drawn like PNG | JPG).
    pub pill_tracks: Vec<Rect>,
    pub popover: Option<Rect>,
    pub pop_items: Vec<(Btn, Rect)>,
    pub dialog: Option<(Rect, Rect, Rect)>,
}

pub(super) struct Pill {
    rect: Option<Rect>,
    items: Vec<(Btn, Rect)>,
    slider: Option<Rect>,
    tracks: Vec<Rect>,
}

/// Annotation tools shown on the editor's top bar (all overlay tools except Crop, which lives
/// on the left image rail).
pub(super) const ANNOT_TOOLS: [Tool; 10] = [
    TOOLS[1], // Select
    TOOLS[2], // Pen
    TOOLS[3], // Highlighter
    TOOLS[4], // Arrow
    TOOLS[5], // Line
    TOOLS[6], // Rect
    TOOLS[7], // Ellipse
    TOOLS[8], // Text
    TOOLS[9], // Counter
    TOOLS[10], // Pixelate
];

impl ImageEditor {
    pub(super) fn layout(&self, g: &Gfx) -> Layout {
        let s = self.s();
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        let top_h = (TOP_H * s).round();
        let rail_w = (RAIL_W * s).round();
        let bot_h = (BOT_H * s).round();
        let pad = (16.0 * s).round();
        let top_bar = Rect::xywh(0.0, 0.0, w, top_h);
        let left_rail = Rect::xywh(0.0, top_h, rail_w, (h - top_h - bot_h).max(1.0));
        let bottom_bar = Rect::xywh(0.0, (h - bot_h).max(top_h), w, bot_h);
        let well = Rect::new(
            left_rail.x1 + (4.0 * s).round(),
            top_bar.y1,
            (w - pad).max(left_rail.x1 + 40.0),
            (bottom_bar.y0 - (12.0 * s).round()).max(top_bar.y1 + 36.0),
        );

        let mut items = Vec::new();
        let mut seps = Vec::new();

        // --- Top bar (annotations + eyedropper + style), centered over well ---
        let btn = (34.0 * s).round();
        let gap = (3.0 * s).round();
        let sep_w = (13.0 * s).round();
        let top_total = ANNOT_TOOLS.len() as f32 * btn
            + 2.0 * btn // Eyedropper + Style
            + 3.0 * sep_w
            + (ANNOT_TOOLS.len() as f32 + 4.0) * gap;
        let mut cx = ((well.cx() - top_total * 0.5).max(left_rail.x1 + pad)).round();
        let ty = (top_bar.cy() - btn * 0.5).round();
        for t in ANNOT_TOOLS {
            items.push((Btn::AnnotTool(t), Rect::xywh(cx, ty, btn, btn)));
            cx += btn + gap;
            if t == Tool::Select {
                let sx = (cx + sep_w * 0.5 - gap * 0.5).round() + 0.5;
                seps.push((Pt::new(sx, ty + 7.0 * s), Pt::new(sx, ty + btn - 7.0 * s)));
                cx += sep_w + gap;
            }
        }
        let sx = (cx + sep_w * 0.5 - gap * 0.5).round() + 0.5;
        seps.push((Pt::new(sx, ty + 7.0 * s), Pt::new(sx, ty + btn - 7.0 * s)));
        cx += sep_w + gap;
        items.push((Btn::Eyedropper, Rect::xywh(cx, ty, btn, btn)));
        cx += btn + gap;
        let sx = (cx + sep_w * 0.5 - gap * 0.5).round() + 0.5;
        seps.push((Pt::new(sx, ty + 7.0 * s), Pt::new(sx, ty + btn - 7.0 * s)));
        cx += sep_w + gap;
        items.push((Btn::Style, Rect::xywh(cx, ty, btn, btn)));

        // --- Left rail (canvas modes, then whole-image rotate / flip) ---
        let rx = (left_rail.cx() - btn * 0.5).round();
        let mut ry = (left_rail.y0 + 8.0 * s).round();
        for b in [Btn::Crop, Btn::Mirror, Btn::Region] {
            items.push((b, Rect::xywh(rx, ry, btn, btn)));
            ry += btn + gap;
        }
        let sy = (ry + 5.0 * s).round() + 0.5;
        seps.push((Pt::new(rx + 6.0 * s, sy), Pt::new(rx + btn - 6.0 * s, sy)));
        ry += (11.0 * s).round();
        // Rotate / flip here always act on the whole image (the Region pill has its own).
        // Resize lives on the dimension pill in the bottom bar, where its popover opens.
        for b in [Btn::RotCcw, Btn::RotCw, Btn::FlipH, Btn::FlipV] {
            items.push((b, Rect::xywh(rx, ry, btn, btn)));
            ry += btn + gap;
        }

        // --- Bottom bar (exact Clack recording-editor proportions & spacing) ---
        let ch = (32.0 * s).round();
        let by = (bottom_bar.cy() - ch * 0.5).round();
        let mut lx = pad;
        let dim_label = format!("{} × {}", self.model.w(), self.model.h());
        let dim_w = (g.measure(&dim_label, 14.0 * s, W_REGULAR).0 + 12.0 * s + 8.0 * s + 14.0 * s + 10.0 * s).round();
        items.push((Btn::DimPill, Rect::xywh(lx, by, dim_w, ch)));
        lx += dim_w + (8.0 * s).round();

        let zb = (32.0 * s).round();
        items.push((Btn::ZoomOut, Rect::xywh(lx, by, zb, ch)));
        lx += zb + (2.0 * s).round();
        let zp_w = (50.0 * s).round();
        items.push((Btn::ZoomReset, Rect::xywh(lx, by, zp_w, ch)));
        lx += zp_w + (2.0 * s).round();
        items.push((Btn::ZoomIn, Rect::xywh(lx, by, zb, ch)));
        lx += zb + (2.0 * s).round();
        items.push((Btn::ZoomFit, Rect::xywh(lx, by, zb, ch)));

        // Right-aligned group: Undo · Redo | PNG/JPG | Discard · Save · Copy
        let bw = |label: &str| (g.measure(label, 14.0 * s, W_SEMIBOLD).0 + 40.0 * s).round();
        let mut rx_r = (w - pad).round();
        let copy_w = bw("Copy");
        rx_r -= copy_w;
        items.push((Btn::Copy, Rect::xywh(rx_r, by, copy_w, ch)));
        rx_r -= (8.0 * s).round();

        let save_w = bw("Save");
        rx_r -= save_w;
        items.push((Btn::Save, Rect::xywh(rx_r, by, save_w, ch)));
        rx_r -= (8.0 * s).round();

        let disc_w = bw("Discard?");
        rx_r -= disc_w;
        items.push((Btn::Discard, Rect::xywh(rx_r, by, disc_w, ch)));
        rx_r -= (12.0 * s).round();

        // PNG | JPG segmented pill (exact match to GIF | MP4 in the recording editor)
        let fmt_w = (124.0 * s).round();
        rx_r -= fmt_w;
        let fmt_track = Rect::xywh(rx_r, by, fmt_w, ch);
        let inset = (2.0 * s).round();
        items.push((Btn::FmtPng, Rect::new(fmt_track.x0 + inset, fmt_track.y0 + inset, fmt_track.cx() - 1.0 * s, fmt_track.y1 - inset)));
        items.push((Btn::FmtJpg, Rect::new(fmt_track.cx() + 1.0 * s, fmt_track.y0 + inset, fmt_track.x1 - inset, fmt_track.y1 - inset)));
        rx_r -= (10.0 * s).round();

        // Undo / Redo
        let ur = (32.0 * s).round();
        rx_r -= ur;
        items.push((Btn::Redo, Rect::xywh(rx_r, by, ur, ch)));
        rx_r -= (2.0 * s).round() + ur;
        items.push((Btn::Undo, Rect::xywh(rx_r, by, ur, ch)));

        // --- Contextual floating pill inside well ---
        let Pill { rect: pill, items: pill_items, slider: pill_slider, tracks: pill_tracks } = self.layout_pill(g, well, s);

        // --- Active popover (Style or Resize) ---
        let (popover, pop_items) = self.layout_popover(g, &items, s, w, h);

        // --- Discard confirmation dialog (matching recording editor) ---
        let dialog = self.confirm.then(|| {
            let dw = (440.0 * s).round();
            let dh = (188.0 * s).round();
            let d = Rect::xywh(((w - dw) * 0.5).round(), ((h - dh) * 0.5).round(), dw, dh);
            let dby = d.y1 - 24.0 * s - 32.0 * s;
            let dbw = ((d.w() - 48.0 * s - 8.0 * s) * 0.5).round();
            let discard = Rect::xywh(d.x0 + 24.0 * s, dby, dbw, (32.0 * s).round());
            let keep = Rect::xywh(discard.x1 + 8.0 * s, dby, dbw, (32.0 * s).round());
            (d, discard, keep)
        });

        Layout {
            bottom_bar,
            well,
            items,
            seps,
            fmt_track,
            pill,
            pill_items,
            pill_slider,
            pill_tracks,
            popover,
            pop_items,
            dialog,
        }
    }

    /// Screen rect of what the active mode edits (mirror output, crop box, region), whose edges
    /// and handles the pill must leave free.
    /// Floating-bar controls stay in place when they have nothing to act on; these are shown
    /// dimmed and ignore the pointer: the fill until straighten or an outward crop exposes
    /// background, Region's Apply until the selection is lifted.
    pub(super) fn pill_enabled(&self, b: Btn) -> bool {
        match b {
            Btn::CropFill(_) => self.model.crop.as_ref().is_some_and(|c| c.exposes_background(self.model.w(), self.model.h())),
            Btn::ModeApply if self.model.crop.is_none() && self.model.mirror.is_none() => self.model.region.patch.is_some(),
            _ => true,
        }
    }

    fn pill_focus(&self, well: Rect) -> Option<Rect> {
        if let Some(m) = &self.model.mirror {
            let (ow, oh) = m.out_size(self.model.w(), self.model.h());
            return Some(self.model.camera.image_rect(well, ow, oh));
        }
        if let Some(c) = &self.model.crop {
            return Some(self.rect_to_screen(well, c.rect));
        }
        let r = self.model.region.patch.as_ref().map(|p| p.rect).or(self.model.region.rect)?;
        Some(self.rect_to_screen(well, r))
    }

    fn layout_pill(&self, g: &Gfx, well: Rect, s: f32) -> Pill {
        let pad = (6.0 * s).round();
        let bh = (30.0 * s).round();
        let gap = (4.0 * s).round();
        let sep = (10.0 * s).round();
        let inset = (2.0 * s).round();
        let tw = |label: &str| (g.measure(label, 12.5 * s, W_SEMIBOLD).0 + 18.0 * s).round();

        enum P {
            B(Btn, f32),
            /// One segmented choice: a framed track with its options inset, like PNG | JPG.
            Seg(Vec<(Btn, f32)>),
            Slider(f32),
            Sep,
        }
        let mut seq: Vec<P> = Vec::new();

        if self.model.mirror.is_some() {
            let sides = [
                (MirrorAxis::Vertical, MirrorDir::Forward),
                (MirrorAxis::Vertical, MirrorDir::Reverse),
                (MirrorAxis::Horizontal, MirrorDir::Forward),
                (MirrorAxis::Horizontal, MirrorDir::Reverse),
            ];
            seq.push(P::Seg(sides.iter().map(|&(a, d)| (Btn::MirrorSide(a, d), tw(mirror_side_label(a, d)))).collect()));
            seq.push(P::Sep);
            seq.push(P::Seg(vec![
                (Btn::MirrorMode(MirrorMode::Replace), tw("Replace")),
                (Btn::MirrorMode(MirrorMode::Extend), tw("Extend")),
            ]));
            seq.push(P::Sep);
            seq.push(P::B(Btn::ModeCancel, tw("Cancel")));
            seq.push(P::B(Btn::ModeApply, tw("Apply")));
        } else if self.model.crop.is_some() {
            seq.push(P::Seg(ASPECT_PRESETS.iter().map(|&p| (Btn::CropAspect(p), tw(p.label()))).collect()));
            seq.push(P::Sep);
            seq.push(P::Slider((SLIDER_W * s).round()));
            // The bar keeps one layout for the whole mode: a control that appeared mid-drag
            // would widen it, re-centre it and move the slider out from under the pointer.
            seq.push(P::Sep);
            let sw = (24.0 * s).round();
            seq.push(P::B(Btn::CropFill(BgFill::Transparent), sw));
            seq.push(P::B(Btn::CropFill(BgFill::White), sw));
            seq.push(P::B(Btn::CropFill(BgFill::Black), sw));
            seq.push(P::Sep);
            seq.push(P::B(Btn::CropReset, tw("Reset")));
            seq.push(P::B(Btn::ModeCancel, tw("Cancel")));
            seq.push(P::B(Btn::ModeApply, tw("Apply")));
        } else if self.model.tool == ModeTool::Region && (self.model.region.rect.is_some() || self.model.region.patch.is_some()) {
            let ib = (30.0 * s).round();
            for op in [PatchOp::FlipH, PatchOp::FlipV, PatchOp::RotateCcw, PatchOp::RotateCw] {
                seq.push(P::B(Btn::Patch(op), ib));
            }
            seq.push(P::Sep);
            seq.push(P::B(Btn::RegionDup, tw("Duplicate")));
            seq.push(P::B(Btn::RegionClear, tw("Clear")));
            seq.push(P::Sep);
            seq.push(P::B(Btn::ModeCancel, tw("Cancel")));
            seq.push(P::B(Btn::ModeApply, tw("Apply")));
        } else {
            return Pill { rect: None, items: Vec::new(), slider: None, tracks: Vec::new() };
        }

        let width = |e: &P| match e {
            P::B(_, w) | P::Slider(w) => *w,
            P::Seg(segs) => segs.iter().map(|(_, w)| w).sum::<f32>() + inset * 2.0,
            P::Sep => sep,
        };
        let total = pad * 2.0 + seq.iter().map(width).sum::<f32>() + gap * (seq.len().saturating_sub(1)) as f32;
        let ph = bh + pad * 2.0;
        // Docked at the bottom of the well. When that would cover what is being edited (an
        // expanded crop box, a region at the bottom edge, with a margin to grab its handles),
        // the top; when both would, inside the box just above its bottom edge, so the edge and
        // its handles stay free.
        let area = well.inflate(-6.0 * s);
        let at = |y: f32| Rect::xywh((well.cx() - total * 0.5).round(), y.round(), total, ph).clamp_into(&area);
        let bottom = at(well.y1 - ph - 12.0 * s);
        let top = at(well.y0 + 12.0 * s);
        let grab = 10.0 * s;
        let clear = |r: &Rect, f: &Rect| r.intersect(&f.inflate(grab)).is_none();
        let pr = match self.pill_focus(well) {
            Some(f) if !clear(&bottom, &f) && clear(&top, &f) => top,
            Some(f) if !clear(&bottom, &f) => at((f.y1 - grab - 4.0 * s - ph).min(bottom.y0)),
            _ => bottom,
        };

        let mut items = Vec::new();
        let mut tracks = Vec::new();
        let mut slider = None;
        let mut cx = pr.x0 + pad;
        let cy = pr.y0 + pad;
        for e in seq {
            let w = width(&e);
            match e {
                P::B(b, w) => items.push((b, Rect::xywh(cx, cy, w, bh))),
                P::Seg(segs) => {
                    tracks.push(Rect::xywh(cx, cy, w, bh));
                    let mut sx = cx + inset;
                    for (b, sw) in segs {
                        items.push((b, Rect::xywh(sx, cy + inset, sw, bh - inset * 2.0)));
                        sx += sw;
                    }
                }
                P::Slider(w) => {
                    let sr = Rect::xywh(cx, cy, w, bh);
                    slider = Some(sr);
                    items.push((Btn::CropAngle, sr));
                }
                P::Sep => {}
            }
            cx += w + gap;
        }
        Pill { rect: Some(pr), items, slider, tracks }
    }

    fn layout_popover(&self, g: &Gfx, items: &[(Btn, Rect)], s: f32, win_w: f32, win_h: f32) -> (Option<Rect>, Vec<(Btn, Rect)>) {
        let bounds = Rect::xywh(6.0 * s, 6.0 * s, win_w - 12.0 * s, win_h - 12.0 * s);
        match self.popover {
            Popover::None => (None, Vec::new()),
            Popover::Style => {
                let Some((_, anchor)) = items.iter().find(|(b, _)| *b == Btn::Style) else {
                    return (None, Vec::new());
                };
                let pad = (10.0 * s).round();
                let sw = (26.0 * s).round();
                let sgap = (6.0 * s).round();
                let n = ov_theme::PALETTE.len() as f32;
                let w = pad * 2.0 + n * sw + (n - 1.0) * sgap;
                let size_h = (30.0 * s).round();
                let h = pad * 2.0 + sw + (10.0 * s).round() + size_h;
                let r = Rect::xywh((anchor.cx() - w * 0.5).round(), (anchor.y1 + 8.0 * s).round(), w, h).clamp_into(&bounds);
                let mut out = Vec::new();
                for i in 0..ov_theme::PALETTE.len() {
                    out.push((Btn::Swatch(i), Rect::xywh(r.x0 + pad + i as f32 * (sw + sgap), r.y0 + pad, sw, sw)));
                }
                let size_w = (44.0 * s).round();
                let total = size_w * 3.0 + sgap * 2.0;
                let sx = r.cx() - total * 0.5;
                let sy = r.y1 - pad - size_h;
                for i in 0..3 {
                    out.push((Btn::Size(i), Rect::xywh((sx + i as f32 * (size_w + sgap)).round(), sy, size_w, size_h)));
                }
                (Some(r), out)
            }
            Popover::Resize => {
                let anchor = items
                    .iter()
                    .find(|(b, _)| *b == Btn::DimPill)
                    .map(|(_, r)| *r)
                    .unwrap_or(Rect::xywh(20.0 * s, win_h - 60.0 * s, 100.0 * s, 32.0 * s));
                let pad = (12.0 * s).round();
                let w = (266.0 * s).round();
                let h = (140.0 * s).round();
                let r = Rect::xywh(anchor.x0, (anchor.y0 - h - 8.0 * s).round(), w, h).clamp_into(&bounds);
                let mut out = Vec::new();
                let inp_w = (94.0 * s).round();
                let inp_h = (30.0 * s).round();
                let lock_w = (30.0 * s).round();
                let row1_y = r.y0 + pad + (18.0 * s).round();
                out.push((Btn::ResizeW, Rect::xywh(r.x0 + pad, row1_y, inp_w, inp_h)));
                out.push((Btn::ResizeLock, Rect::xywh(r.x0 + pad + inp_w + (12.0 * s).round(), row1_y, lock_w, inp_h)));
                out.push((Btn::ResizeH, Rect::xywh(r.x1 - pad - inp_w, row1_y, inp_w, inp_h)));

                let row2_y = row1_y + inp_h + (10.0 * s).round();
                let ph = (26.0 * s).round();
                let pw = ((w - pad * 2.0 - 12.0 * s) / 3.0).round();
                for (i, pct) in [50u32, 75, 200].into_iter().enumerate() {
                    out.push((Btn::ResizePct(pct), Rect::xywh(r.x0 + pad + i as f32 * (pw + 6.0 * s), row2_y, pw, ph)));
                }

                let row3_y = r.y1 - pad - (28.0 * s).round();
                let aw = (g.measure("Apply resize", 12.5 * s, W_SEMIBOLD).0 + 24.0 * s).round();
                out.push((Btn::ResizeApply, Rect::xywh(r.x1 - pad - aw, row3_y, aw, (28.0 * s).round())));
                (Some(r), out)
            }
        }
    }

    // ------------------------------------------------------------------ main paint pass

    pub(super) fn draw(&self, g: &Gfx, l: &Layout) {
        let t = &self.theme;
        let s = self.s();
        if self.mica {
            g.clear(Color::hexa(0, 0.0));
        } else {
            g.clear(t.bg);
        }

        // Subtle bottom bar separator (matching the recording editor — top & rail sit directly on Mica).
        g.fill_rect(
            Rect::new(0.0, l.bottom_bar.y0, self.size.0 as f32, l.bottom_bar.y0 + 1.0),
            t.card_stroke.alpha(if t.dark { 3.0 } else { 1.5 }),
        );

        // Toolbar separators
        let sep_c = t.card_stroke.alpha(if t.dark { 3.0 } else { 1.5 });
        for (a, b) in &l.seps {
            g.line(*a, *b, 1.0, sep_c);
        }

        // Translucent Mica-tinted canvas well (exact match to the recording editor)
        g.fill_rrect(l.well, 8.0 * s, Color::hexa(0x000000, if t.dark { 0.30 } else { 0.07 }));

        // Canvas contents clipped strictly to well
        g.push_clip(l.well.inflate(-1.0));
        self.draw_canvas(g, l, t, s);
        g.pop_clip();

        // Contextual floating pill inside the well
        if let Some(pr) = l.pill {
            self.draw_pill(g, l, t, pr, s);
        }

        // Top bar, left rail, bottom bar items
        self.draw_chrome_items(g, l, t, s);

        // Active popover (Style or Resize)
        if let Some(pr) = l.popover {
            match self.popover {
                Popover::Style => self.draw_style_popover(g, t, pr, &l.pop_items, s),
                Popover::Resize => self.draw_resize_popover(g, t, pr, &l.pop_items, s),
                Popover::None => {}
            }
        }

        // Hover tooltip
        if let (Some(b), true) = (self.hover, self.tooltip_on()) {
            if self.popover == Popover::None && !self.confirm {
                if let Some((_, r)) = l.items.iter().find(|(x, _)| *x == b).or_else(|| l.pill_items.iter().find(|(x, _)| *x == b)) {
                    let (label, key) = tooltip_for(b);
                    if !label.is_empty() {
                        self.draw_tooltip(g, *r, label, key, s);
                    }
                }
            }
        }

        // Discard confirmation dialog
        if let Some((d, discard, keep)) = l.dialog {
            self.draw_dialog(g, t, d, discard, keep, s);
        }
    }

    fn draw_canvas(&self, g: &Gfx, l: &Layout, t: &Theme, s: f32) {
        let (iw, ih) = (self.model.w(), self.model.h());
        let zoom = self.model.camera.zoom;
        let interp = self.canvas_interp(zoom);
        let cell = (8.0 * s).round().max(6.0) as u32;

        // --- Live GPU Split-Axis Mirror Preview ---
        if let Some(m) = &self.model.mirror {
            self.draw_mirror_preview(g, l.well, m, t.dark, cell, interp, s);
            return;
        }

        // --- Live GPU Crop / Straighten / Outward Expand Preview ---
        if let Some(c) = &self.model.crop {
            self.draw_crop_preview(g, l.well, c, t.dark, cell, interp, s);
            return;
        }

        // --- Normal canvas + live annotations + Region Marquee ---
        let img_r = self.model.camera.image_rect(l.well, iw, ih);
        g.shadow(img_r, 2.0, 12.0 * s, 0.24, 2.0 * s);
        g.fill_checkerboard(img_r, t.dark, cell);

        if let Some((_, bmp)) = &self.gpu_img {
            let src = D2D_RECT_F { left: 0.0, top: 0.0, right: iw as f32, bottom: ih as f32 };
            unsafe {
                g.ctx.DrawBitmap(bmp, Some(&img_r.d2d()), 1.0, interp, Some(&src), None);
            }
        }

        // A floating Region patch belongs to the pixels: it sits under the live annotations,
        // exactly where stamping puts it.
        if self.model.tool == ModeTool::Region {
            self.draw_patch_pixels(g, img_r, interp);
        }

        // Live vector annotations rendered in image pixel coordinates via a single GPU transform.
        let img_xform = Matrix3x2::scale(zoom, zoom) * Matrix3x2::translation(img_r.x0, img_r.y0);
        g.push_clip(img_r);
        g.set_transform(img_xform);
        let mosaic = self.mosaic.as_ref().map(|(_, m)| m);
        for a in &self.model.annots {
            a.draw(g, mosaic);
        }
        if let Some(a) = &self.current {
            a.draw(g, mosaic);
        }
        if let Some(te) = &self.text {
            self.draw_text_edit(g, te, zoom, s);
        }
        g.set_transform(Matrix3x2::identity());
        g.pop_clip();

        // Crisp image border
        g.stroke_rect(img_r.inflate(0.5), 1.0, Color::hexa(0xFFFFFF, if t.dark { 0.14 } else { 0.35 }));

        // Subtle pixel grid at high zoom (>= 600%)
        if zoom >= 6.0 {
            self.draw_pixel_grid(g, l.well, img_r, iw, ih, zoom);
        }

        // Hover / selection frame & constant-screen-size grips for annotations
        if self.model.tool == ModeTool::Annot(Tool::Select) || self.model.tool == ModeTool::Annot(Tool::Text) {
            self.draw_annot_selection(g, l.well, iw, ih, s);
        }

        // Region Marquee & Floating Patch
        if self.model.tool == ModeTool::Region {
            self.draw_region_overlay(g, l.well, iw, ih, s);
        }

        // Live Eyedropper loupe
        if self.model.tool == ModeTool::Eyedropper && l.well.contains(self.mouse) && !self.over_floating(l, self.mouse) {
            self.draw_eyedropper_loupe(g, l.well, iw, ih, s);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_mirror_preview(
        &self,
        g: &Gfx,
        well: Rect,
        m: &MirrorState,
        dark: bool,
        cell: u32,
        interp: D2D1_INTERPOLATION_MODE,
        s: f32,
    ) {
        let (iw, ih) = (self.model.w(), self.model.h());
        let (ow, oh) = m.out_size(iw, ih);
        let zoom = self.model.camera.zoom;
        let out_r = self.model.camera.image_rect(well, ow, oh);
        g.shadow(out_r, 2.0, 12.0 * s, 0.24, 2.0 * s);
        g.fill_checkerboard(out_r, dark, cell);

        let bmp = self.preview_bmp.as_ref().or(self.gpu_img.as_ref().map(|(_, b)| b));
        if let Some(bmp) = bmp {
            let xform = Matrix3x2::scale(zoom, zoom) * Matrix3x2::translation(out_r.x0, out_r.y0);
            g.push_clip(out_r);
            g.set_transform(xform);
            unsafe {
                let (wf, hf) = (iw as f32, ih as f32);
                match (m.axis, m.mode) {
                    (MirrorAxis::Vertical, MirrorMode::Replace) => {
                        let p = (m.pos.clamp(0, iw as i32)) as f32;
                        let full = D2D_RECT_F { left: 0.0, top: 0.0, right: wf, bottom: hf };
                        // Base image underneath (covers any un-mirrored tail when p < w/2)
                        g.ctx.DrawBitmap(bmp, Some(&full), 1.0, interp, Some(&full), None);
                        match m.dir {
                            MirrorDir::Forward if p > 0.0 && p < wf => {
                                // Mirror [0..p] onto [p..min(2p, w)] via horizontal flip around x = p.
                                let span = p.min(wf - p);
                                let src = D2D_RECT_F { left: p - span, top: 0.0, right: p, bottom: hf };
                                let dst = D2D_RECT_F { left: p - span, top: 0.0, right: p, bottom: hf };
                                let flip = Matrix3x2 { M11: -1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 2.0 * p, M32: 0.0 };
                                g.set_transform(flip * xform);
                                g.ctx.DrawBitmap(bmp, Some(&dst), 1.0, interp, Some(&src), None);
                            }
                            MirrorDir::Reverse if p > 0.0 && p < wf => {
                                let span = p.min(wf - p);
                                let src = D2D_RECT_F { left: p, top: 0.0, right: p + span, bottom: hf };
                                let dst = src;
                                let flip = Matrix3x2 { M11: -1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 2.0 * p, M32: 0.0 };
                                g.set_transform(flip * xform);
                                g.ctx.DrawBitmap(bmp, Some(&dst), 1.0, interp, Some(&src), None);
                            }
                            _ => {}
                        }
                    }
                    (MirrorAxis::Vertical, MirrorMode::Extend) => {
                        let half = (ow / 2) as f32;
                        match m.dir {
                            MirrorDir::Forward => {
                                let src = D2D_RECT_F { left: 0.0, top: 0.0, right: half, bottom: hf };
                                g.ctx.DrawBitmap(bmp, Some(&src), 1.0, interp, Some(&src), None);
                                let flip = Matrix3x2 { M11: -1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 2.0 * half, M32: 0.0 };
                                g.set_transform(flip * xform);
                                g.ctx.DrawBitmap(bmp, Some(&src), 1.0, interp, Some(&src), None);
                            }
                            MirrorDir::Reverse => {
                                let start = wf - half;
                                let src = D2D_RECT_F { left: start, top: 0.0, right: wf, bottom: hf };
                                let dst_r = D2D_RECT_F { left: half, top: 0.0, right: half * 2.0, bottom: hf };
                                g.ctx.DrawBitmap(bmp, Some(&dst_r), 1.0, interp, Some(&src), None);
                                // Flip dst_r [half..2*half] around x=half → lands on [0..half]
                                let flip = Matrix3x2 { M11: -1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 2.0 * half, M32: 0.0 };
                                g.set_transform(flip * xform);
                                g.ctx.DrawBitmap(bmp, Some(&dst_r), 1.0, interp, Some(&src), None);
                            }
                        }
                    }
                    (MirrorAxis::Horizontal, MirrorMode::Replace) => {
                        let p = (m.pos.clamp(0, ih as i32)) as f32;
                        let full = D2D_RECT_F { left: 0.0, top: 0.0, right: wf, bottom: hf };
                        g.ctx.DrawBitmap(bmp, Some(&full), 1.0, interp, Some(&full), None);
                        match m.dir {
                            MirrorDir::Forward if p > 0.0 && p < hf => {
                                let span = p.min(hf - p);
                                let src = D2D_RECT_F { left: 0.0, top: p - span, right: wf, bottom: p };
                                let flip = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: -1.0, M31: 0.0, M32: 2.0 * p };
                                g.set_transform(flip * xform);
                                g.ctx.DrawBitmap(bmp, Some(&src), 1.0, interp, Some(&src), None);
                            }
                            MirrorDir::Reverse if p > 0.0 && p < hf => {
                                let span = p.min(hf - p);
                                let src = D2D_RECT_F { left: 0.0, top: p, right: wf, bottom: p + span };
                                let flip = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: -1.0, M31: 0.0, M32: 2.0 * p };
                                g.set_transform(flip * xform);
                                g.ctx.DrawBitmap(bmp, Some(&src), 1.0, interp, Some(&src), None);
                            }
                            _ => {}
                        }
                    }
                    (MirrorAxis::Horizontal, MirrorMode::Extend) => {
                        let half = (oh / 2) as f32;
                        match m.dir {
                            MirrorDir::Forward => {
                                let src = D2D_RECT_F { left: 0.0, top: 0.0, right: wf, bottom: half };
                                g.ctx.DrawBitmap(bmp, Some(&src), 1.0, interp, Some(&src), None);
                                let flip = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: -1.0, M31: 0.0, M32: 2.0 * half };
                                g.set_transform(flip * xform);
                                g.ctx.DrawBitmap(bmp, Some(&src), 1.0, interp, Some(&src), None);
                            }
                            MirrorDir::Reverse => {
                                let start = hf - half;
                                let src = D2D_RECT_F { left: 0.0, top: start, right: wf, bottom: hf };
                                let dst_b = D2D_RECT_F { left: 0.0, top: half, right: wf, bottom: half * 2.0 };
                                g.ctx.DrawBitmap(bmp, Some(&dst_b), 1.0, interp, Some(&src), None);
                                let flip = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: -1.0, M31: 0.0, M32: 2.0 * half };
                                g.set_transform(flip * xform);
                                g.ctx.DrawBitmap(bmp, Some(&dst_b), 1.0, interp, Some(&src), None);
                            }
                        }
                    }
                }
            }
            g.set_transform(Matrix3x2::identity());
            g.pop_clip();
        }

        g.stroke_rect(out_r.inflate(0.5), 1.0, Color::hexa(0xFFFFFF, 0.25));

        // Interactive mirror axis line + central drag grip pill
        let accent = self.theme.accent;
        let axis_color = if m.snapped { accent } else { Color::hex(0xFFFFFF) };
        let (a, b, grip_c) = match m.axis {
            MirrorAxis::Vertical => {
                let ax = match m.mode {
                    MirrorMode::Replace => out_r.x0 + m.pos as f32 * zoom,
                    MirrorMode::Extend => out_r.cx(),
                }
                .round()
                    + 0.5;
                (Pt::new(ax, out_r.y0 - 12.0 * s), Pt::new(ax, out_r.y1 + 12.0 * s), Pt::new(ax, out_r.cy()))
            }
            MirrorAxis::Horizontal => {
                let ay = match m.mode {
                    MirrorMode::Replace => out_r.y0 + m.pos as f32 * zoom,
                    MirrorMode::Extend => out_r.cy(),
                }
                .round()
                    + 0.5;
                (Pt::new(out_r.x0 - 12.0 * s, ay), Pt::new(out_r.x1 + 12.0 * s, ay), Pt::new(out_r.cx(), ay))
            }
        };
        // Dark halo + crisp dashed accent/white axis
        unsafe {
            g.brush.SetColor(&Color::hexa(0, 0.45).d2d());
            g.ctx.DrawLine(a.v(), b.v(), &g.brush, 3.5, None);
            g.brush.SetColor(&axis_color.d2d());
            g.ctx.DrawLine(a.v(), b.v(), &g.brush, 1.75, &g.dash);
        }
        // Central drag pill with direction indicator
        let (gw, gh) = match m.axis {
            MirrorAxis::Vertical => (24.0 * s, 34.0 * s),
            MirrorAxis::Horizontal => (34.0 * s, 24.0 * s),
        };
        let gr = Rect::xywh((grip_c.x - gw * 0.5).round(), (grip_c.y - gh * 0.5).round(), gw, gh);
        g.shadow(gr, 8.0 * s, 8.0 * s, 0.35, 2.0 * s);
        g.fill_rrect(gr, 8.0 * s, if m.snapped { accent } else { Color::hexa(0x1E1E24, 0.96) });
        g.stroke_rrect(gr.inflate(-0.5), 8.0 * s, 1.0, Color::hexa(0xFFFFFF, 0.4));
        let arrow = match (m.axis, m.dir) {
            (MirrorAxis::Vertical, MirrorDir::Forward) => "→",
            (MirrorAxis::Vertical, MirrorDir::Reverse) => "←",
            (MirrorAxis::Horizontal, MirrorDir::Forward) => "↓",
            (MirrorAxis::Horizontal, MirrorDir::Reverse) => "↑",
        };
        let arrow_fg = if m.snapped { self.theme.on_accent } else { Color::hex(0xFFFFFF) };
        g.text(arrow, gr, 13.0 * s, W_SEMIBOLD, arrow_fg, Align::Center);

        // Live output dimensions badge in top-left of preview
        let badge = format!("{ow} × {oh}{}", if m.snapped { " · 50%" } else { "" });
        let (tw, th) = g.measure(&badge, 12.0 * s, W_SEMIBOLD);
        let br = Rect::xywh(out_r.x0, (out_r.y0 - th - 14.0 * s).max(well.y0 + 6.0 * s), tw + 16.0 * s, th + 8.0 * s).round();
        g.fill_rrect(br, br.h() * 0.5, Color::hexa(0x16161A, 0.9));
        g.text(&badge, br, 12.0 * s, W_SEMIBOLD, ov_theme::TEXT, Align::Center);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_crop_preview(
        &self,
        g: &Gfx,
        well: Rect,
        c: &super::model::CropState,
        dark: bool,
        cell: u32,
        interp: D2D1_INTERPOLATION_MODE,
        s: f32,
    ) {
        let (iw, ih) = (self.model.w(), self.model.h());
        let zoom = self.model.camera.zoom;
        let img_r = self.model.camera.image_rect(well, iw, ih);
        let crop_s = Rect::new(
            img_r.x0 + c.rect.x0 * zoom,
            img_r.y0 + c.rect.y0 * zoom,
            img_r.x0 + c.rect.x1 * zoom,
            img_r.y0 + c.rect.y1 * zoom,
        );
        let union = img_r.union(&crop_s);

        // Background inside crop rect (checkerboard or solid fill for outward expand / straighten corners)
        if c.fill == BgFill::Transparent {
            g.fill_checkerboard(union, dark, cell);
        } else {
            g.fill_rect(union, c.fill.color());
        }

        // Draw rotated (or straight) image bitmap
        let bmp = self.preview_bmp.as_ref().or(self.gpu_img.as_ref().map(|(_, b)| b));
        if let Some(bmp) = bmp {
            let src = D2D_RECT_F { left: 0.0, top: 0.0, right: iw as f32, bottom: ih as f32 };
            if c.angle_deg.abs() > 0.01 {
                let rot = Matrix3x2::rotation_around(c.angle_deg, Vector2 { X: img_r.cx(), Y: img_r.cy() });
                g.set_transform(rot);
            }
            unsafe {
                g.ctx.DrawBitmap(bmp, Some(&img_r.d2d()), 1.0, interp, Some(&src), None);
            }
            if c.angle_deg.abs() > 0.01 {
                g.set_transform(Matrix3x2::identity());
            }
        }

        // Dim outside the crop box
        let dim = Color::hexa(0x000000, 0.56);
        g.fill_rect(Rect::new(well.x0, well.y0, well.x1, crop_s.y0), dim);
        g.fill_rect(Rect::new(well.x0, crop_s.y1, well.x1, well.y1), dim);
        g.fill_rect(Rect::new(well.x0, crop_s.y0, crop_s.x0, crop_s.y1), dim);
        g.fill_rect(Rect::new(crop_s.x1, crop_s.y0, well.x1, crop_s.y1), dim);

        // Rule-of-thirds / straighten alignment grid
        let grid_a = if matches!(self.drag, Drag::CropHandle { .. } | Drag::CropMove { .. } | Drag::CropAngle) {
            0.35
        } else {
            0.16
        };
        let gc = Color::hexa(0xFFFFFF, grid_a);
        for i in 1..3 {
            let f = i as f32 / 3.0;
            let gx = (crop_s.x0 + crop_s.w() * f).round() + 0.5;
            let gy = (crop_s.y0 + crop_s.h() * f).round() + 0.5;
            g.line(Pt::new(gx, crop_s.y0), Pt::new(gx, crop_s.y1), 1.0, gc);
            g.line(Pt::new(crop_s.x0, gy), Pt::new(crop_s.x1, gy), 1.0, gc);
        }

        // Crisp crop border + 8 grab handles
        g.stroke_rect(crop_s.inflate(1.5), 1.0, Color::hexa(0, 0.45));
        g.stroke_rect(crop_s.inflate(0.5), 1.25, Color::hex(0xFFFFFF));
        draw_box_handles(g, crop_s, s, self.theme.accent);

        // Live output W x H badge
        let (ow, oh) = c.out_size();
        let label = if c.angle_deg.abs() > 0.05 {
            format!("{ow} × {oh}  ·  {:.1}°", c.angle_deg)
        } else {
            format!("{ow} × {oh}")
        };
        let (tw, th) = g.measure(&label, 12.0 * s, W_SEMIBOLD);
        let br = Rect::xywh(crop_s.x0, (crop_s.y0 - th - 14.0 * s).max(well.y0 + 6.0 * s), tw + 16.0 * s, th + 8.0 * s).round();
        g.fill_rrect(br, br.h() * 0.5, Color::hexa(0x16161A, 0.9));
        g.text(&label, br, 12.0 * s, W_SEMIBOLD, ov_theme::TEXT, Align::Center);
    }

    fn draw_patch_pixels(&self, g: &Gfx, img_r: Rect, interp: D2D1_INTERPOLATION_MODE) {
        let (Some(p), Some((_, pbmp))) = (&self.model.region.patch, &self.gpu_patch) else { return };
        let zoom = self.model.camera.zoom;
        let pr = Rect::new(img_r.x0 + p.rect.x0 * zoom, img_r.y0 + p.rect.y0 * zoom, img_r.x0 + p.rect.x1 * zoom, img_r.y0 + p.rect.y1 * zoom);
        let src = D2D_RECT_F { left: 0.0, top: 0.0, right: p.pixels.w as f32, bottom: p.pixels.h as f32 };
        unsafe {
            g.ctx.DrawBitmap(pbmp, Some(&pr.d2d()), 1.0, interp, Some(&src), None);
        }
    }

    fn draw_region_overlay(&self, g: &Gfx, well: Rect, iw: u32, ih: u32, s: f32) {
        let zoom = self.model.camera.zoom;
        let img_r = self.model.camera.image_rect(well, iw, ih);

        if let Some(p) = &self.model.region.patch {
            let pr = Rect::new(
                img_r.x0 + p.rect.x0 * zoom,
                img_r.y0 + p.rect.y0 * zoom,
                img_r.x0 + p.rect.x1 * zoom,
                img_r.y0 + p.rect.y1 * zoom,
            );
            g.stroke_rect(pr.inflate(0.5), 1.0, Color::hexa(0, 0.45));
            g.stroke_rect_dashed(pr, 1.5, self.theme.accent);
            draw_box_handles(g, pr, s, self.theme.accent);
            return;
        }

        let sel = match &self.drag {
            Drag::RegionSelect { start } => Some(Rect::from_pts(*start, self.model.camera.screen_to_img(well, iw, ih, self.mouse)).round()),
            _ => self.model.region.rect,
        };
        if let Some(r) = sel.filter(|r| r.w() >= 1.0 && r.h() >= 1.0) {
            let sr = Rect::new(img_r.x0 + r.x0 * zoom, img_r.y0 + r.y0 * zoom, img_r.x0 + r.x1 * zoom, img_r.y0 + r.y1 * zoom);
            g.stroke_rect(sr.inflate(0.5), 1.0, Color::hexa(0, 0.55));
            g.stroke_rect_dashed(sr, 1.5, Color::hex(0xFFFFFF));
        }
    }

    fn draw_pixel_grid(&self, g: &Gfx, well: Rect, img_r: Rect, iw: u32, ih: u32, zoom: f32) {
        let alpha = ((zoom - 6.0) / 4.0).clamp(0.0, 1.0) * 0.14;
        let c = Color::hexa(0xFFFFFF, alpha);
        let x0 = ((well.x0 - img_r.x0) / zoom).floor().max(0.0) as u32;
        let x1 = ((well.x1 - img_r.x0) / zoom).ceil().min(iw as f32) as u32;
        let y0 = ((well.y0 - img_r.y0) / zoom).floor().max(0.0) as u32;
        let y1 = ((well.y1 - img_r.y0) / zoom).ceil().min(ih as f32) as u32;
        let top = img_r.y0.max(well.y0);
        let bot = img_r.y1.min(well.y1);
        let left = img_r.x0.max(well.x0);
        let right = img_r.x1.min(well.x1);
        for x in x0..=x1 {
            let sx = (img_r.x0 + x as f32 * zoom).round() + 0.5;
            g.line(Pt::new(sx, top), Pt::new(sx, bot), 1.0, c);
        }
        for y in y0..=y1 {
            let sy = (img_r.y0 + y as f32 * zoom).round() + 0.5;
            g.line(Pt::new(left, sy), Pt::new(right, sy), 1.0, c);
        }
    }

    fn draw_annot_selection(&self, g: &Gfx, well: Rect, iw: u32, ih: u32, s: f32) {
        let zoom = self.model.camera.zoom;
        let img_r = self.model.camera.image_rect(well, iw, ih);
        let map_r = |r: Rect| Rect::new(img_r.x0 + r.x0 * zoom, img_r.y0 + r.y0 * zoom, img_r.x0 + r.x1 * zoom, img_r.y0 + r.y1 * zoom);
        let map_p = |p: Pt| Pt::new(img_r.x0 + p.x * zoom, img_r.y0 + p.y * zoom);

        if self.text.is_none() {
            if let Some(hi) = self.hover_annot.filter(|i| Some(*i) != self.model.selected) {
                if let Some(a) = self.model.annots.get(hi) {
                    g.stroke_rect_dashed(map_r(a.bounds(g)).inflate(4.0 * s), 1.0, Color::hexa(0xFFFFFF, 0.6));
                }
            }
            if let Some(si) = self.model.selected {
                if let Some(a) = self.model.annots.get(si) {
                    let frame = match &a.shape {
                        Shape::Line(..) | Shape::Arrow(..) => None,
                        Shape::Rect(p, q) | Shape::Ellipse(p, q) | Shape::Pixelate(p, q) => Some(map_r(Rect::from_pts(*p, *q))),
                        _ => Some(map_r(a.bounds(g)).inflate(4.0 * s)),
                    };
                    if let Some(fr) = frame {
                        g.stroke_rect(fr.inflate(0.5), 1.0, Color::hexa(0, 0.35));
                        g.stroke_rect_dashed(fr, 1.0, self.theme.accent);
                    }
                    let k = (4.0 * s).round();
                    for (_, q) in grips(a) {
                        let p = map_p(q);
                        let sq = Rect::new(p.x - k, p.y - k, p.x + k, p.y + k);
                        g.fill_rect(sq.inflate(1.0), Color::hexa(0, 0.35));
                        g.fill_rect(sq, self.theme.accent);
                        g.fill_rect(sq.inflate(-1.5 * s), Color::hex(0xFFFFFF));
                    }
                }
            }
        }
    }

    fn draw_text_edit(&self, g: &Gfx, te: &super::TextEdit, zoom: f32, s: f32) {
        te.annot.draw(g, None);
        let Shape::Text { pos, size, .. } = &te.annot.shape else { return };
        let b = te.annot.bounds(g).inflate(4.0 * s / zoom);
        g.stroke_rect_dashed(b, 1.0 / zoom, Color::hexa(0xFFFFFF, 0.75));
        if self.caret_on {
            if let Some(l) = te.annot.text_layout(g) {
                let idx = te.text()[..te.caret].encode_utf16().count() as u32;
                let (mut x, mut y) = (0.0f32, 0.0f32);
                let mut m = DWRITE_HIT_TEST_METRICS::default();
                unsafe {
                    let _ = l.HitTestTextPosition(idx, false, &mut x, &mut y, &mut m);
                }
                let h = if m.height > 0.0 { m.height } else { *size * 1.3 };
                let cx = pos.x + x;
                g.line(Pt::new(cx, pos.y + y), Pt::new(cx, pos.y + y + h), (1.5 * s / zoom).max(1.0 / zoom), te.annot.color);
            }
        }
    }

    fn draw_eyedropper_loupe(&self, g: &Gfx, well: Rect, iw: u32, ih: u32, s: f32) {
        let p = self.model.camera.screen_to_img(well, iw, ih, self.mouse);
        let (ix, iy) = (p.x.floor() as i32, p.y.floor() as i32);
        if ix < 0 || iy < 0 || ix >= iw as i32 || iy >= ih as i32 {
            return;
        }
        let (r, gg, b, a) = self.model.image.pixel_straight(ix as u32, iy as u32);
        let col = Color::hex(((r as u32) << 16) | ((gg as u32) << 8) | b as u32);
        let ring_c = Pt::new(self.mouse.x, self.mouse.y);
        let rad = (20.0 * s).round();
        g.stroke_circle(ring_c, rad + 2.0 * s, 2.0 * s, Color::hexa(0, 0.45));
        g.stroke_circle(ring_c, rad, 4.0 * s, col);
        g.stroke_circle(ring_c, rad - 2.0 * s, 1.0, Color::hexa(0xFFFFFF, 0.75));
        let label = if a < 255 {
            format!("#{r:02X}{gg:02X}{b:02X} ({}%)", (a as u32 * 100) / 255)
        } else {
            format!("#{r:02X}{gg:02X}{b:02X}")
        };
        let (tw, th) = g.measure(&label, 11.5 * s, W_SEMIBOLD);
        let pw = (tw + 26.0 * s).round();
        let ph = (th + 8.0 * s).round();
        let pr = Rect::xywh((self.mouse.x + 26.0 * s).round(), (self.mouse.y + 18.0 * s).round(), pw, ph).clamp_into(&well.inflate(-6.0 * s));
        g.shadow(pr, 6.0 * s, 8.0 * s, 0.25, 2.0 * s);
        g.fill_rrect(pr, 6.0 * s, Color::hexa(0x16161A, 0.94));
        let sw = Rect::xywh(pr.x0 + 6.0 * s, pr.cy() - 5.0 * s, 10.0 * s, 10.0 * s);
        g.fill_rrect(sw, 2.5 * s, col);
        g.stroke_rrect(sw, 2.5 * s, 1.0, Color::hexa(0xFFFFFF, 0.35));
        g.text(&label, Rect::new(sw.x1 + 6.0 * s, pr.y0, pr.x1, pr.y1), 11.5 * s, W_SEMIBOLD, ov_theme::TEXT, Align::Left);
    }

    fn draw_chrome_items(&self, g: &Gfx, l: &Layout, t: &Theme, s: f32) {
        let brad = fluent::RADIUS * s;
        let icon = 18.0 * s;

        // PNG | JPG segmented control frame (exact Fluent frame used by GIF | MP4)
        fluent::control_frame(g, t, l.fmt_track, State { hover: false, pressed: false }, s);

        for (b, r) in &l.items {
            let hovered = self.hover == Some(*b);
            let pressed = self.pressed == Some(*b) && hovered;
            let st = State { hover: hovered, pressed };

            match b {
                Btn::Copy => {
                    accent_button(g, t, *r, "Copy", st, s, true);
                    continue;
                }
                Btn::Save => {
                    fluent::button(g, t, *r, "Save", st, s);
                    continue;
                }
                Btn::Discard => {
                    // Subtle borderless until hovered; armed (first click) turns critical red — matching recording editor.
                    if self.discard_armed {
                        g.fill_rrect(*r, brad, t.critical.alpha(if hovered { 0.9 } else { 1.0 }));
                        g.text("Discard?", *r, 14.0 * s, W_SEMIBOLD, Color::hex(0x000000), Align::Center);
                    } else {
                        if pressed {
                            g.fill_rrect(*r, brad, t.subtle_pressed);
                        } else if hovered {
                            g.fill_rrect(*r, brad, t.subtle_hover);
                        }
                        g.text("Discard", *r, 14.0 * s, W_REGULAR, t.text2, Align::Center);
                    }
                    continue;
                }
                Btn::FmtPng | Btn::FmtJpg => {
                    let on = (*b == Btn::FmtPng) == (self.model.format == Format::Png);
                    let label = if *b == Btn::FmtPng { "PNG" } else { "JPG" };
                    segment(g, t, *r, label, on, st, 14.0 * s, s);
                    continue;
                }
                Btn::DimPill => {
                    let open = self.popover == Popover::Resize;
                    fluent::control_frame(g, t, *r, State { hover: hovered || open, pressed }, s);
                    let dim = format!("{} × {}", self.model.w(), self.model.h());
                    g.text(&dim, Rect::new(r.x0 + 12.0 * s, r.y0, r.x1 - 22.0 * s, r.y1), 14.0 * s, W_REGULAR, t.text, Align::Left);
                    g.icon(Icon::Chevron, Pt::new(r.x1 - 10.0 * s - 6.0 * s, r.cy()), 14.0 * s, t.text2);
                    continue;
                }
                Btn::ZoomReset => {
                    if pressed {
                        g.fill_rrect(*r, brad, t.subtle_pressed);
                    } else if hovered {
                        g.fill_rrect(*r, brad, t.subtle_hover);
                    }
                    let pct = format!("{}%", (self.model.camera.zoom * 100.0).round() as i32);
                    g.text(&pct, *r, 14.0 * s, W_REGULAR, t.text2, Align::Center);
                    continue;
                }
                _ => {}
            }

            let disabled = match b {
                Btn::Undo => !self.model.can_undo(),
                Btn::Redo => !self.model.can_redo(),
                _ => false,
            };
            let active = match b {
                Btn::AnnotTool(tool) => self.model.tool == ModeTool::Annot(*tool),
                Btn::Eyedropper => self.model.tool == ModeTool::Eyedropper,
                Btn::Crop => self.model.tool == ModeTool::Crop,
                Btn::Mirror => self.model.tool == ModeTool::Mirror,
                Btn::Region => self.model.tool == ModeTool::Region,
                Btn::Style => self.popover == Popover::Style,
                Btn::Resize => self.popover == Popover::Resize,
                _ => false,
            };

            if active {
                let bg = if matches!(b, Btn::Style | Btn::Resize) { t.control_pressed } else { t.accent };
                g.fill_rrect(*r, brad, bg);
            } else if pressed && !disabled {
                g.fill_rrect(*r, brad, t.subtle_pressed);
            } else if hovered && !disabled {
                g.fill_rrect(*r, brad, t.subtle_hover);
            }

            let fg = if disabled {
                t.disabled
            } else if active && !matches!(b, Btn::Style | Btn::Resize) {
                t.on_accent
            } else {
                t.text
            };
            let c = r.center();
            match b {
                Btn::AnnotTool(tool) => g.icon(tool.icon(), c, icon, fg),
                Btn::Eyedropper => g.icon(Icon::Eyedropper, c, icon, fg),
                Btn::Style => {
                    let col = self.model.color;
                    g.stroke_circle(c, 9.5 * s, 1.5 * s, t.strong);
                    let dot = [3.5, 5.0, 7.0][self.model.size] * s;
                    g.fill_circle(c, dot, col);
                    if col.luma() < 0.15 {
                        g.stroke_circle(c, dot, 1.0, Color::hexa(0xFFFFFF, 0.5));
                    }
                }
                Btn::Crop => g.icon(Icon::Crop, c, icon, fg),
                Btn::Mirror => g.icon(Icon::Mirror, c, icon, fg),
                Btn::Region => g.icon(Icon::Area, c, icon, fg),
                Btn::RotCcw => g.icon(Icon::RotateCcw, c, icon, fg),
                Btn::RotCw => g.icon(Icon::RotateCw, c, icon, fg),
                Btn::FlipH => g.icon(Icon::FlipH, c, icon, fg),
                Btn::FlipV => g.icon(Icon::FlipV, c, icon, fg),
                Btn::Resize => g.icon(Icon::Resize, c, icon, fg),
                Btn::ZoomOut => g.icon(Icon::ZoomOut, c, 17.5 * s, fg),
                Btn::ZoomIn => g.icon(Icon::ZoomIn, c, 17.5 * s, fg),
                Btn::ZoomFit => g.icon(Icon::Fit, c, 16.5 * s, fg),
                Btn::Undo => g.icon(Icon::Undo, c, 17.0 * s, fg),
                Btn::Redo => g.icon(Icon::Redo, c, 17.0 * s, fg),
                _ => {}
            }
        }
    }

    fn draw_pill(&self, g: &Gfx, l: &Layout, t: &Theme, pr: Rect, s: f32) {
        draw_flyout(g, t, pr, 8.0 * s, s);
        let rad = fluent::RADIUS * s;
        for tr in &l.pill_tracks {
            fluent::control_frame(g, t, *tr, State { hover: false, pressed: false }, s);
        }
        for (b, r) in &l.pill_items {
            let hovered = self.hover == Some(*b);
            let pressed = self.pressed == Some(*b) && hovered;
            let st = State { hover: hovered, pressed };

            // Segmented choices: the chosen option is accent-filled, as in PNG | JPG.
            let seg = match *b {
                Btn::MirrorSide(a, d) => {
                    Some((mirror_side_label(a, d), self.model.mirror.as_ref().is_some_and(|m| m.axis == a && m.dir == d)))
                }
                Btn::MirrorMode(md) => Some((
                    if md == MirrorMode::Replace { "Replace" } else { "Extend" },
                    self.model.mirror.as_ref().is_some_and(|m| m.mode == md),
                )),
                Btn::CropAspect(ap) => Some((ap.label(), self.model.crop.as_ref().is_some_and(|c| c.aspect == ap))),
                _ => None,
            };
            if let Some((label, on)) = seg {
                segment(g, t, *r, label, on, st, 12.5 * s, s);
                continue;
            }
            if *b == Btn::ModeApply {
                accent_button(g, t, *r, "Apply", st, s, self.pill_enabled(*b));
                continue;
            }

            if *b == Btn::CropAngle {
                if let Some(c) = &self.model.crop {
                    let (track_x0, track_x1) = slider_track(*r, s);
                    let cy = r.cy();
                    let mid = (track_x0 + track_x1) * 0.5;
                    let frac = (c.angle_deg + 45.0) / 90.0;
                    let kx = track_x0 + (track_x1 - track_x0) * frac.clamp(0.0, 1.0);
                    g.line(Pt::new(track_x0, cy), Pt::new(track_x1, cy), 2.5 * s, t.strong.alpha(0.45));
                    if (kx - mid).abs() > 1.0 {
                        g.line(Pt::new(mid, cy), Pt::new(kx, cy), 2.5 * s, t.accent);
                    }
                    g.line(Pt::new(mid, cy - 4.0 * s), Pt::new(mid, cy + 4.0 * s), 1.0, t.text2);
                    g.fill_circle(Pt::new(kx, cy), 6.0 * s, t.accent);
                    g.stroke_circle(Pt::new(kx, cy), 6.0 * s, 1.5 * s, Color::hex(0xFFFFFF));
                    // Tenths while they matter (the arrow keys step by 0.1°).
                    let deg = if c.angle_deg.abs() < 9.95 { format!("{:.1}°", c.angle_deg) } else { format!("{:.0}°", c.angle_deg) };
                    g.text(&deg, Rect::new(track_x1 + 4.0 * s, r.y0, r.x1, r.y1), 11.5 * s, W_SEMIBOLD, t.text, Align::Right);
                }
                continue;
            }

            if let Btn::CropFill(fill) = b {
                let on = self.model.crop.as_ref().is_some_and(|c| c.fill == *fill);
                let sq = r.inflate(-3.0 * s);
                if *fill == BgFill::Transparent {
                    g.fill_checkerboard(sq, false, (4.0 * s).round().max(4.0) as u32);
                } else {
                    g.fill_rrect(sq, 4.0 * s, fill.color());
                }
                g.stroke_rrect(
                    sq,
                    4.0 * s,
                    if on { 2.0 * s } else { 1.0 },
                    if on { t.accent } else { t.strong },
                );
                if !self.pill_enabled(*b) {
                    // Nothing to fill yet: faded into the bar.
                    g.fill_rrect(sq.inflate(2.0 * s), 5.0 * s, flyout_bg(t).alpha(0.62));
                }
                continue;
            }

            // Everything else is a subtle (borderless) button.
            if pressed {
                g.fill_rrect(*r, rad, t.subtle_pressed);
            } else if hovered {
                g.fill_rrect(*r, rad, t.subtle_hover);
            }
            let fg = t.text;
            match b {
                Btn::Patch(op) => {
                    let icon = match op {
                        PatchOp::FlipH => Icon::FlipH,
                        PatchOp::FlipV => Icon::FlipV,
                        PatchOp::RotateCcw => Icon::RotateCcw,
                        PatchOp::RotateCw => Icon::RotateCw,
                    };
                    g.icon(icon, r.center(), 17.0 * s, fg);
                }
                Btn::CropReset => g.text("Reset", *r, 12.5 * s, W_SEMIBOLD, fg, Align::Center),
                Btn::RegionDup => g.text("Duplicate", *r, 12.5 * s, W_SEMIBOLD, fg, Align::Center),
                Btn::RegionClear => g.text("Clear", *r, 12.5 * s, W_SEMIBOLD, fg, Align::Center),
                Btn::ModeCancel => g.text("Cancel", *r, 12.5 * s, W_SEMIBOLD, fg, Align::Center),
                _ => {}
            }
        }
    }

    fn draw_style_popover(&self, g: &Gfx, t: &Theme, pr: Rect, items: &[(Btn, Rect)], s: f32) {
        draw_flyout(g, t, pr, 12.0 * s, s);
        for (b, r) in items {
            let hovered = self.hover == Some(*b);
            match b {
                Btn::Swatch(i) => {
                    let c = r.center();
                    let rad = r.w() * 0.5 - 3.0 * s;
                    if self.model.palette_idx == Some(*i) {
                        g.stroke_circle(c, rad + 2.5 * s, 2.0 * s, t.text);
                    } else if hovered {
                        g.stroke_circle(c, rad + 2.5 * s, 2.0 * s, t.text2);
                    }
                    g.fill_circle(c, rad, ov_theme::palette(*i));
                    if ov_theme::palette(*i).luma() < 0.15 || (!t.dark && ov_theme::palette(*i).luma() > 0.85) {
                        g.stroke_circle(c, rad, 1.0, t.strong);
                    }
                }
                Btn::Size(i) => {
                    let on = *i == self.model.size;
                    if on {
                        g.fill_rrect(*r, 7.0 * s, t.accent);
                    } else if hovered {
                        g.fill_rrect(*r, 7.0 * s, t.subtle_hover);
                    }
                    let w = [2.0, 4.0, 7.0][*i] * s;
                    let cy = r.cy();
                    g.line(Pt::new(r.x0 + 12.0 * s, cy), Pt::new(r.x1 - 12.0 * s, cy), w, if on { t.on_accent } else { t.text });
                }
                _ => {}
            }
        }
    }

    fn draw_resize_popover(&self, g: &Gfx, t: &Theme, pr: Rect, items: &[(Btn, Rect)], s: f32) {
        let Some(rp) = &self.model.resize else { return };
        draw_flyout(g, t, pr, 12.0 * s, s);
        let pad = (12.0 * s).round();
        g.text("Width (px)", Rect::xywh(pr.x0 + pad, pr.y0 + 8.0 * s, 94.0 * s, 16.0 * s), 11.5 * s, W_MEDIUM, t.text2, Align::Left);
        g.text("Height (px)", Rect::xywh(pr.x1 - pad - 94.0 * s, pr.y0 + 8.0 * s, 94.0 * s, 16.0 * s), 11.5 * s, W_MEDIUM, t.text2, Align::Left);

        for (b, r) in items {
            let hovered = self.hover == Some(*b);
            let pressed = self.pressed == Some(*b) && hovered;
            match b {
                Btn::ResizeW | Btn::ResizeH => {
                    let focused = (*b == Btn::ResizeW && rp.focused == ResizeField::Width)
                        || (*b == Btn::ResizeH && rp.focused == ResizeField::Height);
                    g.fill_rrect(*r, fluent::RADIUS * s, if focused { t.input_active } else { t.control });
                    g.stroke_rrect(
                        r.inflate(-0.5),
                        fluent::RADIUS * s,
                        if focused { 1.5 * s } else { 1.0 },
                        if focused { t.accent } else { t.stroke_top },
                    );
                    let tb = if *b == Btn::ResizeW { &rp.w_box } else { &rp.h_box };
                    let txt = tb.text();
                    let tr = Rect::new(r.x0 + 8.0 * s, r.y0, r.x1 - 8.0 * s, r.y1);
                    g.text(&txt, tr, 13.5 * s, W_REGULAR, t.text, Align::Left);
                    if focused && self.caret_on {
                        let before: String = txt.chars().take(tb.caret).collect();
                        let tw = g.measure(&before, 13.5 * s, W_REGULAR).0;
                        let cx = (tr.x0 + tw).min(tr.x1 - 2.0).round() + 0.5;
                        g.line(Pt::new(cx, r.y0 + 6.0 * s), Pt::new(cx, r.y1 - 6.0 * s), 1.5, t.text);
                    }
                }
                Btn::ResizeLock => {
                    if rp.lock_aspect {
                        g.fill_rrect(*r, fluent::RADIUS * s, t.accent.alpha(0.22));
                    } else if hovered {
                        g.fill_rrect(*r, fluent::RADIUS * s, t.subtle_hover);
                    }
                    g.icon(
                        if rp.lock_aspect { Icon::Lock } else { Icon::Unlock },
                        r.center(),
                        16.0 * s,
                        if rp.lock_aspect { t.accent_text } else { t.text2 },
                    );
                }
                Btn::ResizePct(pct) => {
                    fluent::control_frame(g, t, *r, State { hover: hovered, pressed }, s);
                    let lbl = format!("{pct}%");
                    g.text(&lbl, *r, 12.5 * s, W_REGULAR, t.text, Align::Center);
                }
                Btn::ResizeApply => {
                    let ok = rp.target_size().is_some();
                    let bg = if !ok {
                        t.control
                    } else if pressed {
                        t.accent_pressed
                    } else if hovered {
                        t.accent_hover
                    } else {
                        t.accent
                    };
                    g.fill_rrect(*r, fluent::RADIUS * s, bg);
                    let fg = if ok { t.on_accent } else { t.disabled };
                    g.text("Apply resize", *r, 13.0 * s, W_SEMIBOLD, fg, Align::Center);
                }
                _ => {}
            }
        }
    }

    fn draw_tooltip(&self, g: &Gfx, anchor: Rect, label: &str, key: &str, s: f32) {
        let fs = 12.0 * s;
        let (lw, lh) = g.measure(label, fs, W_MEDIUM);
        let (kw, _) = if key.is_empty() { (0.0, 0.0) } else { g.measure(key, fs, W_MEDIUM) };
        let pad = 9.0 * s;
        let w = (lw + if key.is_empty() { 0.0 } else { kw + 10.0 * s } + pad * 2.0).round();
        let h = (lh + 10.0 * s).round();
        let (ww, wh) = (self.size.0 as f32, self.size.1 as f32);
        let bounds = Rect::xywh(6.0 * s, 6.0 * s, ww - 12.0 * s, wh - 12.0 * s);
        // Beside a left-rail button (below it would cover the next one), else below or above.
        let r = if anchor.x1 <= (RAIL_W * s).round() + 1.0 {
            Rect::xywh((anchor.x1 + 8.0 * s).round(), (anchor.cy() - h * 0.5).round(), w, h)
        } else {
            let y = if anchor.y1 + 8.0 * s + h <= bounds.y1 { anchor.y1 + 8.0 * s } else { anchor.y0 - 8.0 * s - h };
            Rect::xywh((anchor.cx() - w * 0.5).round(), y.round(), w, h)
        }
        .clamp_into(&bounds);
        let t = &self.theme;
        g.shadow(r, 6.0 * s, 8.0 * s, if t.dark { 0.25 } else { 0.14 }, 2.0 * s);
        g.fill_rrect(r, 6.0 * s, flyout_bg(t));
        g.stroke_rrect(r.inflate(-0.5), 6.0 * s - 0.5, 1.0, t.stroke_top);
        g.text(label, Rect::new(r.x0 + pad, r.y0, r.x1, r.y1), fs, W_MEDIUM, t.text, Align::Left);
        if !key.is_empty() {
            g.text(key, Rect::new(r.x0, r.y0, r.x1 - pad, r.y1), fs, W_MEDIUM, t.text2, Align::Right);
        }
    }

    fn draw_dialog(&self, g: &Gfx, t: &Theme, d: Rect, discard: Rect, keep: Rect, s: f32) {
        let full = Rect::xywh(0.0, 0.0, self.size.0 as f32, self.size.1 as f32);
        g.fill_rect(full, Color::hexa(0x000000, if t.dark { 0.40 } else { 0.25 }));
        g.shadow(d, 8.0 * s, 24.0 * s, 0.45, 6.0 * s);
        g.fill_rrect(d, 8.0 * s, if t.dark { Color::hex(0x2B2B2B) } else { Color::hex(0xFFFFFF) });
        g.stroke_rrect(d.inflate(-0.5), 8.0 * s, 1.0, t.stroke_top);
        let p = 24.0 * s;
        g.text("Discard this image?", Rect::xywh(d.x0 + p, d.y0 + 20.0 * s, d.w() - p * 2.0, 32.0 * s), 20.0 * s, W_SEMIBOLD, t.text, Align::Left);
        g.text(
            "It hasn't been saved or copied.",
            Rect::xywh(d.x0 + p, d.y0 + 60.0 * s, d.w() - p * 2.0, 24.0 * s),
            14.0 * s,
            W_REGULAR,
            t.text2,
            Align::Left,
        );
        let st = |b: Btn| State { hover: self.hover == Some(b), pressed: self.pressed == Some(b) && self.hover == Some(b) };
        accent_button(g, t, discard, "Discard", st(Btn::DlgDiscard), s, true);
        fluent::button(g, t, keep, "Keep editing", st(Btn::DlgKeep), s);
    }
}

/// One option of a segmented choice (PNG | JPG, aspect presets, mirror sides): accent-filled
/// when chosen, subtle hover otherwise. `r` is already inset in its `control_frame` track.
#[allow(clippy::too_many_arguments)]
fn segment(g: &Gfx, t: &Theme, r: Rect, label: &str, on: bool, st: State, size: f32, s: f32) {
    if on {
        g.fill_rrect(r, 3.0 * s, t.accent);
    } else if st.pressed {
        g.fill_rrect(r, 3.0 * s, t.subtle_pressed);
    } else if st.hover {
        g.fill_rrect(r, 3.0 * s, t.subtle_hover);
    }
    let (fg, weight) = if on { (t.on_accent, W_SEMIBOLD) } else { (t.text, W_REGULAR) };
    g.text(label, r, size, weight, fg, Align::Center);
}

/// Mirror pill label: which side is copied onto which (the axis follows from it).
fn mirror_side_label(axis: MirrorAxis, dir: MirrorDir) -> &'static str {
    match (axis, dir) {
        (MirrorAxis::Vertical, MirrorDir::Forward) => "L → R",
        (MirrorAxis::Vertical, MirrorDir::Reverse) => "R → L",
        (MirrorAxis::Horizontal, MirrorDir::Forward) => "T → B",
        (MirrorAxis::Horizontal, MirrorDir::Reverse) => "B → T",
    }
}

fn accent_button(g: &Gfx, t: &Theme, r: Rect, label: &str, st: State, s: f32, enabled: bool) {
    let fill = if !enabled {
        t.control
    } else if st.pressed {
        t.accent_pressed
    } else if st.hover {
        t.accent_hover
    } else {
        t.accent
    };
    g.fill_rrect(r, fluent::RADIUS * s, fill);
    let size = if r.h() < 31.0 * s { 12.5 } else { 14.0 };
    g.text(label, r, size * s, W_SEMIBOLD, if enabled { t.on_accent } else { t.disabled }, Align::Center);
}

fn flyout_bg(t: &Theme) -> Color {
    if t.dark {
        Color::hex(0x2C2C2C)
    } else {
        Color::hex(0xF9F9F9)
    }
}

/// Fluent theme-aware floating surface (exact match to recording editor menus).
fn draw_flyout(g: &Gfx, t: &Theme, r: Rect, rad: f32, s: f32) {
    g.shadow(r, rad, 16.0 * s, if t.dark { 0.35 } else { 0.16 }, 4.0 * s);
    g.fill_rrect(r, rad, flyout_bg(t));
    g.stroke_rrect(r.inflate(-0.5), rad - 0.5, 1.0, t.stroke_top);
}

fn draw_box_handles(g: &Gfx, r: Rect, s: f32, accent: Color) {
    let k = (4.5 * s).round();
    let pts = [
        Pt::new(r.x0, r.y0),
        Pt::new(r.cx(), r.y0),
        Pt::new(r.x1, r.y0),
        Pt::new(r.x1, r.cy()),
        Pt::new(r.x1, r.y1),
        Pt::new(r.cx(), r.y1),
        Pt::new(r.x0, r.y1),
        Pt::new(r.x0, r.cy()),
    ];
    let small = r.w() < 44.0 * s || r.h() < 44.0 * s;
    for (i, p) in pts.iter().enumerate() {
        if small && i % 2 == 1 {
            continue;
        }
        let sq = Rect::new(p.x - k, p.y - k, p.x + k, p.y + k);
        g.fill_rect(sq.inflate(1.0), Color::hexa(0, 0.4));
        g.fill_rect(sq, accent);
        g.fill_rect(sq.inflate(-1.5 * s), Color::hex(0xFFFFFF));
    }
}

fn tooltip_for(b: Btn) -> (&'static str, &'static str) {
    match b {
        Btn::AnnotTool(t) => match t {
            Tool::Select => ("Select annotation", "S"),
            Tool::Pen => ("Pen", "P"),
            Tool::Highlighter => ("Highlighter", "H"),
            Tool::Arrow => ("Arrow", "A"),
            Tool::Line => ("Line", "L"),
            Tool::Rect => ("Rectangle", "R"),
            Tool::Ellipse => ("Ellipse", "E"),
            Tool::Text => ("Text", "T"),
            Tool::Counter => ("Step number", "N"),
            Tool::Pixelate => ("Pixelate (redact)", "B"),
            Tool::Crop => ("Crop", "C"),
        },
        Btn::Eyedropper => ("Eyedropper (Shift: copy hex)", "I"),
        Btn::Style => ("Color & size", "1–8  [ ]"),
        Btn::Crop => ("Crop, straighten, expand", "C"),
        Btn::Mirror => ("Mirror one side onto the other", "M"),
        Btn::Region => ("Select region", "G"),
        Btn::RotCcw => ("Rotate image left", "Alt+Left"),
        Btn::RotCw => ("Rotate image right", "Alt+Right"),
        Btn::FlipH => ("Flip image left to right", "Alt+H"),
        Btn::FlipV => ("Flip image top to bottom", "Alt+V"),
        Btn::Patch(PatchOp::RotateCcw) => ("Rotate selection left", "Alt+Left"),
        Btn::Patch(PatchOp::RotateCw) => ("Rotate selection right", "Alt+Right"),
        Btn::Patch(PatchOp::FlipH) => ("Flip selection left to right", "Alt+H"),
        Btn::Patch(PatchOp::FlipV) => ("Flip selection top to bottom", "Alt+V"),
        Btn::MirrorSide(MirrorAxis::Vertical, MirrorDir::Forward) => ("Left side onto the right", ""),
        Btn::MirrorSide(MirrorAxis::Vertical, MirrorDir::Reverse) => ("Right side onto the left", ""),
        Btn::MirrorSide(MirrorAxis::Horizontal, MirrorDir::Forward) => ("Top onto the bottom", ""),
        Btn::MirrorSide(MirrorAxis::Horizontal, MirrorDir::Reverse) => ("Bottom onto the top", ""),
        Btn::MirrorMode(MirrorMode::Replace) => ("Keep the size", ""),
        Btn::MirrorMode(MirrorMode::Extend) => ("Keep one side and add its mirror", ""),
        Btn::CropAngle => ("Straighten (double-click: 0°)", "Left / Right"),
        Btn::CropFill(BgFill::Transparent) => ("Transparent outside the image", ""),
        Btn::CropFill(BgFill::White) => ("White outside the image", ""),
        Btn::CropFill(BgFill::Black) => ("Black outside the image", ""),
        Btn::ModeCancel => ("Cancel", "Esc"),
        Btn::ModeApply => ("Apply", "Enter"),
        Btn::DimPill => ("Click to resize image", ""),
        Btn::ZoomOut => ("Zoom out", "Ctrl+-"),
        Btn::ZoomReset => ("Reset to 100%", "Ctrl+1"),
        Btn::ZoomIn => ("Zoom in", "Ctrl++"),
        Btn::ZoomFit => ("Fit to window", "Ctrl+0"),
        Btn::Undo => ("Undo", "Ctrl+Z"),
        Btn::Redo => ("Redo", "Ctrl+Y"),
        _ => ("", ""),
    }
}
