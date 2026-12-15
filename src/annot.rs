//! Annotation model and rendering. Coordinates are capture pixels (overlay space), so the
//! same drawing code renders the live overlay and the exported image (with a translation).

use std::cell::RefCell;

use windows::core::PCWSTR;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::IDWriteTextLayout;
use windows::Win32::UI::WindowsAndMessaging::{IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE};

use crate::gfx::{layout_size, Gfx, W_BOLD, W_SEMIBOLD};
use crate::icons::Icon;
use crate::util::{Color, Pt, Rect};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tool {
    Crop,
    /// Select an annotation to move, reshape, restyle, delete or (text) edit it.
    Select,
    Pen,
    Highlighter,
    Arrow,
    Line,
    Rect,
    Ellipse,
    Text,
    Counter,
    Pixelate,
}

pub const TOOLS: [Tool; 11] = [
    Tool::Crop,
    Tool::Select,
    Tool::Pen,
    Tool::Highlighter,
    Tool::Arrow,
    Tool::Line,
    Tool::Rect,
    Tool::Ellipse,
    Tool::Text,
    Tool::Counter,
    Tool::Pixelate,
];

impl Tool {
    pub fn id(self) -> &'static str {
        match self {
            Tool::Crop => "crop",
            Tool::Select => "select",
            Tool::Pen => "pen",
            Tool::Highlighter => "highlighter",
            Tool::Arrow => "arrow",
            Tool::Line => "line",
            Tool::Rect => "rect",
            Tool::Ellipse => "ellipse",
            Tool::Text => "text",
            Tool::Counter => "counter",
            Tool::Pixelate => "pixelate",
        }
    }
    pub fn from_id(s: &str) -> Tool {
        TOOLS.iter().copied().find(|t| t.id() == s).unwrap_or(Tool::Arrow)
    }
    pub fn label(self) -> &'static str {
        match self {
            Tool::Crop => "Move / resize area",
            Tool::Select => "Select annotation",
            Tool::Pen => "Pen",
            Tool::Highlighter => "Highlighter",
            Tool::Arrow => "Arrow",
            Tool::Line => "Line",
            Tool::Rect => "Rectangle",
            Tool::Ellipse => "Ellipse",
            Tool::Text => "Text",
            Tool::Counter => "Step number",
            Tool::Pixelate => "Pixelate (redact)",
        }
    }
    pub fn key(self) -> char {
        match self {
            Tool::Crop => 'V',
            Tool::Select => 'S',
            Tool::Pen => 'P',
            Tool::Highlighter => 'H',
            Tool::Arrow => 'A',
            Tool::Line => 'L',
            Tool::Rect => 'R',
            Tool::Ellipse => 'E',
            Tool::Text => 'T',
            Tool::Counter => 'N',
            Tool::Pixelate => 'B',
        }
    }
    pub fn icon(self) -> Icon {
        match self {
            Tool::Crop => Icon::Crop,
            Tool::Select => Icon::Select,
            Tool::Pen => Icon::Pen,
            Tool::Highlighter => Icon::Highlighter,
            Tool::Arrow => Icon::Arrow,
            Tool::Line => Icon::Line,
            Tool::Rect => Icon::Rect,
            Tool::Ellipse => Icon::Ellipse,
            Tool::Text => Icon::Text,
            Tool::Counter => Icon::Counter,
            Tool::Pixelate => Icon::Pixelate,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Shape {
    Pen(Vec<Pt>),
    Highlighter(Vec<Pt>),
    Line(Pt, Pt),
    Arrow(Pt, Pt),
    Rect(Pt, Pt),
    Ellipse(Pt, Pt),
    Text { pos: Pt, text: String, size: f32 },
    Counter { center: Pt, n: u32, r: f32 },
    Pixelate(Pt, Pt),
}

pub struct Annot {
    pub shape: Shape,
    pub color: Color,
    pub width: f32,
    geom: RefCell<Option<ID2D1Geometry>>,
    layout: RefCell<Option<IDWriteTextLayout>>,
}

impl Clone for Annot {
    fn clone(&self) -> Self {
        Annot::new(self.shape.clone(), self.color, self.width)
    }
}

/// Pixelation source: per-block average colors of the whole capture.
pub struct Mosaic {
    pub bitmap: ID2D1Bitmap1,
    pub block: f32,
}

impl Annot {
    pub fn new(shape: Shape, color: Color, width: f32) -> Annot {
        Annot { shape, color, width, geom: RefCell::new(None), layout: RefCell::new(None) }
    }

    /// Call after mutating `shape` in place (live drawing).
    pub fn invalidate(&self) {
        *self.geom.borrow_mut() = None;
        *self.layout.borrow_mut() = None;
    }

    /// Moves the annotation by `d` (a text keeps its layout: it doesn't depend on the position).
    pub fn translate(&mut self, d: Pt) {
        match &mut self.shape {
            Shape::Pen(pts) | Shape::Highlighter(pts) => pts.iter_mut().for_each(|p| *p = p.add(d)),
            Shape::Line(a, b) | Shape::Arrow(a, b) | Shape::Rect(a, b) | Shape::Ellipse(a, b) | Shape::Pixelate(a, b) => {
                *a = a.add(d);
                *b = b.add(d);
            }
            Shape::Text { pos, .. } => *pos = pos.add(d),
            Shape::Counter { center, .. } => *center = center.add(d),
        }
        *self.geom.borrow_mut() = None;
    }

    /// Maps every geometric point in the annotation through `f`; text keeps its upright orientation
    /// by mapping its bounding-box center (using `text_size` if known) instead of flipping glyphs.
    fn map_pts(&mut self, f: impl Fn(Pt) -> Pt, text_size: Option<(f32, f32)>) {
        match &mut self.shape {
            Shape::Pen(pts) | Shape::Highlighter(pts) => pts.iter_mut().for_each(|p| *p = f(*p)),
            Shape::Line(a, b) | Shape::Arrow(a, b) => {
                *a = f(*a);
                *b = f(*b);
            }
            Shape::Rect(a, b) | Shape::Ellipse(a, b) | Shape::Pixelate(a, b) => {
                let p = f(*a);
                let q = f(*b);
                *a = Pt::new(p.x.min(q.x), p.y.min(q.y));
                *b = Pt::new(p.x.max(q.x), p.y.max(q.y));
            }
            Shape::Counter { center, .. } => *center = f(*center),
            Shape::Text { pos, size, .. } => {
                let (tw, th) = text_size.unwrap_or((*size, *size * 1.2));
                let c = Pt::new(pos.x + tw * 0.5, pos.y + th * 0.5);
                let nc = f(c);
                *pos = Pt::new((nc.x - tw * 0.5).round(), (nc.y - th * 0.5).round());
            }
        }
        *self.geom.borrow_mut() = None;
    }

    fn text_box(&self, g: Option<&Gfx>) -> Option<(f32, f32)> {
        if !matches!(self.shape, Shape::Text { .. }) {
            return None;
        }
        g.and_then(|g| self.text_layout(g)).map(|l| layout_size(&l))
    }

    /// Mirrors horizontally inside an image of width `w`.
    pub fn flip_h(&mut self, w: f32, g: Option<&Gfx>) {
        let tb = self.text_box(g);
        self.map_pts(|p| Pt::new(w - p.x, p.y), tb);
    }

    /// Mirrors vertically inside an image of height `h`.
    pub fn flip_v(&mut self, h: f32, g: Option<&Gfx>) {
        let tb = self.text_box(g);
        self.map_pts(|p| Pt::new(p.x, h - p.y), tb);
    }

    /// Rotates 90° clockwise inside an image of size `w × h` (new size `h × w`).
    pub fn rotate_cw(&mut self, _w: f32, h: f32, g: Option<&Gfx>) {
        let tb = self.text_box(g);
        self.map_pts(|p| Pt::new(h - p.y, p.x), tb);
    }

    /// Rotates 90° counter-clockwise inside an image of size `w × h` (new size `h × w`).
    pub fn rotate_ccw(&mut self, w: f32, _h: f32, g: Option<&Gfx>) {
        let tb = self.text_box(g);
        self.map_pts(|p| Pt::new(p.y, w - p.x), tb);
    }

    /// Scales coordinates by `(sx, sy)` and stroke / text / counter size proportionally.
    pub fn scale_by(&mut self, sx: f32, sy: f32) {
        let avg = ((sx + sy) * 0.5).max(0.05);
        self.width = (self.width * avg).max(1.0);
        match &mut self.shape {
            Shape::Pen(pts) | Shape::Highlighter(pts) => pts.iter_mut().for_each(|p| *p = Pt::new(p.x * sx, p.y * sy)),
            Shape::Line(a, b) | Shape::Arrow(a, b) | Shape::Rect(a, b) | Shape::Ellipse(a, b) | Shape::Pixelate(a, b) => {
                *a = Pt::new(a.x * sx, a.y * sy);
                *b = Pt::new(b.x * sx, b.y * sy);
            }
            Shape::Text { pos, size, .. } => {
                *pos = Pt::new(pos.x * sx, pos.y * sy);
                *size = (*size * avg).max(6.0);
            }
            Shape::Counter { center, r, .. } => {
                *center = Pt::new(center.x * sx, center.y * sy);
                *r = (*r * avg).max(4.0);
            }
        }
        self.invalidate();
    }

    /// Whether `p` is on the annotation, give or take `tol` pixels: on the drawn line of
    /// lines, arrows, strokes and outlines (not inside an empty rectangle or ellipse), inside
    /// texts, step numbers and pixelated areas.
    pub fn hit(&self, g: &Gfx, p: Pt, tol: f32) -> bool {
        if !self.bounds(g).inflate(tol).contains(p) {
            return false;
        }
        let near = tol + self.width * 0.5;
        match &self.shape {
            Shape::Text { .. } => true,
            Shape::Counter { center, r, .. } => center.dist(p) <= r + tol,
            Shape::Pixelate(a, b) => Rect::from_pts(*a, *b).inflate(tol).contains(p),
            Shape::Pen(pts) | Shape::Highlighter(pts) => match pts.as_slice() {
                [only] => only.dist(p) <= near,
                pts => pts.windows(2).any(|s| seg_dist(p, s[0], s[1]) <= near),
            },
            Shape::Line(a, b) => seg_dist(p, *a, *b) <= near,
            Shape::Arrow(a, b) => {
                // The head is wider than the shaft: a circle around the tip stands in for it.
                let head = arrow_head(self.width, a.dist(*b));
                seg_dist(p, *a, *b) <= near || b.dist(p) <= head * 0.7 + tol
            }
            Shape::Rect(a, b) => {
                let r = Rect::from_pts(*a, *b);
                let (dx, dy) = ((r.x0 - p.x).max(p.x - r.x1), (r.y0 - p.y).max(p.y - r.y1));
                // Outside: distance to the rectangle; inside: to the nearest side.
                let d = if dx > 0.0 || dy > 0.0 { Pt::new(dx.max(0.0), dy.max(0.0)).len() } else { (-dx).min(-dy) };
                d <= near
            }
            Shape::Ellipse(a, b) => {
                let r = Rect::from_pts(*a, *b);
                let (rx, ry) = (r.w() * 0.5, r.h() * 0.5);
                let c = r.center();
                if rx < 1.0 || ry < 1.0 {
                    return seg_dist(p, *a, *b) <= near;
                }
                let q = p.sub(c);
                let k = ((q.x / rx).powi(2) + (q.y / ry).powi(2)).sqrt();
                if k < 1e-6 {
                    return rx.min(ry) <= near;
                }
                // Distance to the outline along the ray from the centre (close enough for a
                // hit test).
                q.len() * (1.0 - 1.0 / k).abs() <= near
            }
        }
    }

    /// Cheap fingerprint of what the annotation looks like (the overlay redraws a screen
    /// when it changes).
    pub fn summary(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut h = DefaultHasher::new();
        let pt = |h: &mut DefaultHasher, p: &Pt| {
            p.x.to_bits().hash(h);
            p.y.to_bits().hash(h);
        };
        match &self.shape {
            Shape::Pen(p) | Shape::Highlighter(p) => {
                p.len().hash(&mut h);
                if let Some(l) = p.last() {
                    pt(&mut h, l);
                }
            }
            Shape::Line(a, b) | Shape::Arrow(a, b) | Shape::Rect(a, b) | Shape::Ellipse(a, b) | Shape::Pixelate(a, b) => {
                pt(&mut h, a);
                pt(&mut h, b);
            }
            Shape::Text { pos, text, size } => {
                pt(&mut h, pos);
                text.hash(&mut h);
                size.to_bits().hash(&mut h);
            }
            Shape::Counter { center, n, r } => {
                pt(&mut h, center);
                n.hash(&mut h);
                r.to_bits().hash(&mut h);
            }
        }
        for c in [self.color.r, self.color.g, self.color.b, self.color.a, self.width] {
            c.to_bits().hash(&mut h);
        }
        h.finish()
    }

    /// Whether the annotation is big enough to keep (filters accidental clicks).
    pub fn is_meaningful(&self) -> bool {
        match &self.shape {
            Shape::Pen(p) | Shape::Highlighter(p) => !p.is_empty(),
            Shape::Line(a, b) | Shape::Arrow(a, b) => a.dist(*b) >= 4.0,
            Shape::Rect(a, b) | Shape::Ellipse(a, b) | Shape::Pixelate(a, b) => {
                (a.x - b.x).abs() >= 3.0 && (a.y - b.y).abs() >= 3.0
            }
            Shape::Text { text, .. } => !text.trim().is_empty(),
            Shape::Counter { .. } => true,
        }
    }

    pub fn text_layout(&self, g: &Gfx) -> Option<IDWriteTextLayout> {
        let Shape::Text { text, size, .. } = &self.shape else { return None };
        if self.layout.borrow().is_none() {
            let l = g.layout(if text.is_empty() { " " } else { text }, *size, W_SEMIBOLD, true);
            *self.layout.borrow_mut() = Some(l);
        }
        self.layout.borrow().clone()
    }

    /// Bounding box (hit tests start here; the Select tool outlines it).
    pub fn bounds(&self, g: &Gfx) -> Rect {
        match &self.shape {
            Shape::Text { pos, size, .. } => {
                let (w, h) = self.text_layout(g).map(|l| layout_size(&l)).unwrap_or((*size, *size));
                Rect::xywh(pos.x, pos.y, w.max(size * 0.5), h)
            }
            Shape::Counter { center, r, .. } => Rect::new(center.x - r, center.y - r, center.x + r, center.y + r),
            Shape::Pen(p) | Shape::Highlighter(p) => {
                let mut r = Rect::new(f32::MAX, f32::MAX, f32::MIN, f32::MIN);
                for q in p {
                    r = Rect::new(r.x0.min(q.x), r.y0.min(q.y), r.x1.max(q.x), r.y1.max(q.y));
                }
                r.inflate(self.width)
            }
            // The head's wings reach out further than the line.
            Shape::Arrow(a, b) => Rect::from_pts(*a, *b).inflate(self.width.max(arrow_head(self.width, a.dist(*b)) * 0.58 + 1.0)),
            Shape::Line(a, b) | Shape::Rect(a, b) | Shape::Ellipse(a, b) | Shape::Pixelate(a, b) => Rect::from_pts(*a, *b).inflate(self.width),
        }
    }

    pub fn draw(&self, g: &Gfx, mosaic: Option<&Mosaic>) {
        let c = self.color;
        let w = self.width;
        unsafe {
            match &self.shape {
                Shape::Pen(pts) => self.draw_stroke(g, pts, w, c),
                Shape::Highlighter(pts) => self.draw_stroke(g, pts, w, c.alpha(0.42)),
                Shape::Line(a, b) => g.line(*a, *b, w, c),
                Shape::Arrow(a, b) => {
                    if let Some(geom) = self.cached(|| arrow_geom(g, *a, *b, w)) {
                        g.fill_geom(&geom, c);
                        g.stroke_geom(&geom, (w * 0.35).max(1.0), c);
                    }
                }
                Shape::Rect(a, b) => {
                    let r = Rect::from_pts(*a, *b);
                    let rad = (w * 0.9).min(r.w() * 0.5).min(r.h() * 0.5);
                    let rr = D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: rad, radiusY: rad };
                    g.brush.SetColor(&c.d2d());
                    g.ctx.DrawRoundedRectangle(&rr, &g.brush, w, &g.round);
                }
                Shape::Ellipse(a, b) => {
                    let r = Rect::from_pts(*a, *b);
                    let e = D2D1_ELLIPSE { point: r.center().v(), radiusX: r.w() * 0.5, radiusY: r.h() * 0.5 };
                    g.brush.SetColor(&c.d2d());
                    g.ctx.DrawEllipse(&e, &g.brush, w, None);
                }
                Shape::Text { pos, .. } => {
                    if let Some(l) = self.text_layout(g) {
                        g.draw_layout(&l, *pos, c);
                    }
                }
                Shape::Counter { center, n, r } => {
                    g.fill_circle(center.add(Pt::new(0.0, r * 0.08)), r + r * 0.12, Color::hexa(0, 0.25));
                    g.fill_circle(*center, *r, c);
                    g.stroke_circle(*center, *r - r * 0.04, (r * 0.12).max(1.5), Color::hex(0xFFFFFF));
                    let fg = if c.luma() > 0.62 { Color::hex(0x111111) } else { Color::hex(0xFFFFFF) };
                    let label = n.to_string();
                    let fs = if *n >= 10 { r * 0.95 } else { r * 1.12 };
                    let l = g.layout(&label, fs, W_BOLD, true);
                    let (tw, th) = layout_size(&l);
                    g.draw_layout(&l, Pt::new(center.x - tw * 0.5, center.y - th * 0.5 - r * 0.02), fg);
                }
                Shape::Pixelate(a, b) => {
                    let r = Rect::from_pts(*a, *b).round();
                    if r.is_empty() {
                        return;
                    }
                    if let Some(m) = mosaic {
                        let src = Rect::new(r.x0 / m.block, r.y0 / m.block, r.x1 / m.block, r.y1 / m.block);
                        g.ctx.DrawBitmap(
                            &m.bitmap,
                            Some(&r.d2d()),
                            1.0,
                            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                            Some(&src.d2d()),
                            None,
                        );
                    }
                }
            }
        }
    }

    fn cached(&self, build: impl FnOnce() -> Option<ID2D1Geometry>) -> Option<ID2D1Geometry> {
        if self.geom.borrow().is_none() {
            *self.geom.borrow_mut() = build();
        }
        self.geom.borrow().clone()
    }

    fn draw_stroke(&self, g: &Gfx, pts: &[Pt], w: f32, c: Color) {
        if pts.len() == 1 {
            g.fill_circle(pts[0], w * 0.5, c);
            return;
        }
        if let Some(geom) = self.cached(|| smooth_path(g, pts)) {
            g.stroke_geom(&geom, w, c);
        }
    }
}

/// Distance from `p` to the segment `a`–`b`.
fn seg_dist(p: Pt, a: Pt, b: Pt) -> f32 {
    let ab = b.sub(a);
    let len2 = ab.x * ab.x + ab.y * ab.y;
    if len2 < 1e-6 {
        return p.dist(a);
    }
    let t = (((p.x - a.x) * ab.x + (p.y - a.y) * ab.y) / len2).clamp(0.0, 1.0);
    p.dist(a.add(ab.scale(t)))
}

/// Smooth freehand path: quadratic Béziers through segment midpoints.
fn smooth_path(g: &Gfx, pts: &[Pt]) -> Option<ID2D1Geometry> {
    g.path(|s| unsafe {
        s.BeginFigure(pts[0].v(), D2D1_FIGURE_BEGIN_HOLLOW);
        if pts.len() == 2 {
            s.AddLine(pts[1].v());
        } else {
            for i in 1..pts.len() - 1 {
                let mid = pts[i].lerp(pts[i + 1], 0.5);
                s.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT { point1: pts[i].v(), point2: mid.v() });
            }
            s.AddLine(pts[pts.len() - 1].v());
        }
        s.EndFigure(D2D1_FIGURE_END_OPEN);
    })
    .ok()
}

/// Length of an arrow's head (line width `w`, arrow length `len`); its wings reach 0.58 of it
/// to each side.
fn arrow_head(w: f32, len: f32) -> f32 {
    (w * 3.4 + 9.0).min(len * 0.6)
}

/// Tapered arrow with swept-back head, as a single filled outline.
fn arrow_geom(g: &Gfx, a: Pt, b: Pt, w: f32) -> Option<ID2D1Geometry> {
    let len = a.dist(b);
    if len < 1.0 {
        return None;
    }
    let dir = b.sub(a).scale(1.0 / len);
    let perp = Pt::new(-dir.y, dir.x);
    let head = arrow_head(w, len);
    let hw = head * 0.58;
    let base = b.sub(dir.scale(head * 0.78));
    let wing = b.sub(dir.scale(head));
    let tail_w = (w * 0.22).max(0.6);
    let shaft_w = w * 0.5;
    let pts = [
        a.add(perp.scale(tail_w)),
        base.add(perp.scale(shaft_w)),
        wing.add(perp.scale(hw)),
        b,
        wing.sub(perp.scale(hw)),
        base.sub(perp.scale(shaft_w)),
        a.sub(perp.scale(tail_w)),
    ];
    g.path(|s| unsafe {
        s.BeginFigure(pts[0].v(), D2D1_FIGURE_BEGIN_FILLED);
        for p in &pts[1..] {
            s.AddLine(p.v());
        }
        s.EndFigure(D2D1_FIGURE_END_CLOSED);
    })
    .ok()
}

// ------------------------------------------------------------------ shared editing helpers

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Handle {
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

/// What a style change gives the selected annotation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Restyle {
    Color,
    Size,
}

/// A point of a selected annotation that reshapes it: the ends of a line or arrow, the
/// corners and sides of a rectangle, ellipse or pixelated area.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Grip {
    Start,
    End,
    Side(Handle),
}

/// The grips of an annotation and where they are.
pub fn grips(a: &Annot) -> Vec<(Grip, Pt)> {
    match &a.shape {
        Shape::Line(p, q) | Shape::Arrow(p, q) => vec![(Grip::Start, *p), (Grip::End, *q)],
        Shape::Rect(p, q) | Shape::Ellipse(p, q) | Shape::Pixelate(p, q) => {
            let r = Rect::from_pts(*p, *q);
            vec![
                (Grip::Side(Handle::NW), Pt::new(r.x0, r.y0)),
                (Grip::Side(Handle::N), Pt::new(r.cx(), r.y0)),
                (Grip::Side(Handle::NE), Pt::new(r.x1, r.y0)),
                (Grip::Side(Handle::E), Pt::new(r.x1, r.cy())),
                (Grip::Side(Handle::SE), Pt::new(r.x1, r.y1)),
                (Grip::Side(Handle::S), Pt::new(r.cx(), r.y1)),
                (Grip::Side(Handle::SW), Pt::new(r.x0, r.y1)),
                (Grip::Side(Handle::W), Pt::new(r.x0, r.cy())),
            ]
        }
        _ => Vec::new(),
    }
}

/// `orig` with grip `grip` dragged by `d` (Shift: lines snap to 45° steps).
pub fn reshape(orig: &Shape, grip: Grip, d: Pt, shift: bool) -> Shape {
    let end = |fixed: Pt, moved: Pt| if shift { snap_angle(fixed, moved.add(d)) } else { moved.add(d) };
    match (orig, grip) {
        (Shape::Line(a, b), Grip::Start) => Shape::Line(end(*b, *a), *b),
        (Shape::Line(a, b), Grip::End) => Shape::Line(*a, end(*a, *b)),
        (Shape::Arrow(a, b), Grip::Start) => Shape::Arrow(end(*b, *a), *b),
        (Shape::Arrow(a, b), Grip::End) => Shape::Arrow(*a, end(*a, *b)),
        (Shape::Rect(a, b) | Shape::Ellipse(a, b) | Shape::Pixelate(a, b), Grip::Side(h)) => {
            let mut r = Rect::from_pts(*a, *b);
            if matches!(h, Handle::W | Handle::NW | Handle::SW) {
                r.x0 += d.x;
            }
            if matches!(h, Handle::E | Handle::NE | Handle::SE) {
                r.x1 += d.x;
            }
            if matches!(h, Handle::N | Handle::NW | Handle::NE) {
                r.y0 += d.y;
            }
            if matches!(h, Handle::S | Handle::SW | Handle::SE) {
                r.y1 += d.y;
            }
            let (p, q) = (Pt::new(r.x0.min(r.x1), r.y0.min(r.y1)), Pt::new(r.x0.max(r.x1), r.y0.max(r.y1)));
            match orig {
                Shape::Rect(..) => Shape::Rect(p, q),
                Shape::Ellipse(..) => Shape::Ellipse(p, q),
                _ => Shape::Pixelate(p, q),
            }
        }
        _ => orig.clone(),
    }
}

/// Live update of the shape being drawn. Shift constrains angles / proportions.
pub fn update_shape(shape: &mut Shape, p: Pt, shift: bool) {
    match shape {
        Shape::Pen(pts) | Shape::Highlighter(pts) => {
            if shift {
                let first = pts[0];
                pts.clear();
                pts.push(first);
                pts.push(p);
            } else if pts.last().is_none_or(|l| l.dist(p) >= 1.0) {
                pts.push(p);
            }
        }
        Shape::Line(a, b) | Shape::Arrow(a, b) => {
            *b = if shift { snap_angle(*a, p) } else { p };
        }
        Shape::Rect(a, b) | Shape::Ellipse(a, b) | Shape::Pixelate(a, b) => {
            *b = if shift { square(*a, p) } else { p };
        }
        _ => {}
    }
}

pub fn snap_angle(a: Pt, p: Pt) -> Pt {
    let d = p.sub(a);
    let len = d.len();
    let step = std::f32::consts::FRAC_PI_4;
    let ang = (d.y.atan2(d.x) / step).round() * step;
    Pt::new(a.x + ang.cos() * len, a.y + ang.sin() * len)
}

pub fn square(a: Pt, p: Pt) -> Pt {
    let d = p.sub(a);
    let m = d.x.abs().max(d.y.abs());
    Pt::new(a.x + m * d.x.signum(), a.y + m * d.y.signum())
}

pub fn grip_cursor(g: Grip) -> PCWSTR {
    match g {
        Grip::Side(h) => handle_cursor(h),
        _ => IDC_SIZEALL,
    }
}

pub fn handle_cursor(h: Handle) -> PCWSTR {
    match h {
        Handle::N | Handle::S => IDC_SIZENS,
        Handle::E | Handle::W => IDC_SIZEWE,
        Handle::NW | Handle::SE => IDC_SIZENWSE,
        Handle::NE | Handle::SW => IDC_SIZENESW,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annot_rotate_and_flip_round_trip() {
        let mut arrow = Annot::new(Shape::Arrow(Pt::new(10.0, 20.0), Pt::new(70.0, 40.0)), Color::hex(0xFF0000), 4.0);
        let orig = arrow.summary();
        arrow.rotate_cw(100.0, 60.0, None);
        if let Shape::Arrow(a, b) = arrow.shape {
            assert_eq!(a, Pt::new(40.0, 10.0));
            assert_eq!(b, Pt::new(20.0, 70.0));
        } else {
            panic!("expected arrow");
        }
        arrow.rotate_ccw(60.0, 100.0, None);
        assert_eq!(arrow.summary(), orig);
        arrow.flip_h(100.0, None);
        arrow.flip_h(100.0, None);
        assert_eq!(arrow.summary(), orig);
        arrow.flip_v(60.0, None);
        arrow.flip_v(60.0, None);
        assert_eq!(arrow.summary(), orig);
    }

    #[test]
    fn annot_rect_stays_normalized_after_flip_and_rotate() {
        let mut r = Annot::new(Shape::Pixelate(Pt::new(10.0, 5.0), Pt::new(30.0, 25.0)), Color::hex(0), 2.0);
        r.flip_h(100.0, None);
        let Shape::Pixelate(a, b) = r.shape else { panic!() };
        assert_eq!((a, b), (Pt::new(70.0, 5.0), Pt::new(90.0, 25.0)));
        r.rotate_cw(100.0, 50.0, None);
        let Shape::Pixelate(a, b) = r.shape else { panic!() };
        assert_eq!((a, b), (Pt::new(25.0, 70.0), Pt::new(45.0, 90.0)));
    }
}
