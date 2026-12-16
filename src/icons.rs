//! Vector toolbar icons. Defined as SVG path data on a 24×24 grid, parsed once into
//! Direct2D geometries and stroked at any size, so they stay crisp at every DPI.

use windows::core::{Interface, Result};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows_numerics::{Matrix3x2, Vector2};

use crate::gfx::Gfx;
use crate::util::{Color, Pt};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Icon {
    Crop,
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
    Undo,
    Redo,
    Save,
    Copy,
    Close,
    Check,
    Alert,
    Folder,
    Monitor,
    File,
    Search,
    Window,
    Contrast,
    Power,
    Clock,
    WinLogo,
    Area,
    Video,
    Stop,
    Pause,
    Play,
    Trash,
    Chevron,
    SkipBack,
    SkipFwd,
    Download,
    Camera,
    ChevronRight,
    Keyboard,
    Edit,
    Mirror,
    RotateCcw,
    RotateCw,
    FlipH,
    FlipV,
    Resize,
    Eyedropper,
    ZoomIn,
    ZoomOut,
    Fit,
    Lock,
    Unlock,
    Duplicate,
    /// Text inside scan corners: recognize the text in an area.
    TextScan,
}

const ALL: [Icon; 55] = [
    Icon::Crop,
    Icon::Select,
    Icon::Pen,
    Icon::Highlighter,
    Icon::Arrow,
    Icon::Line,
    Icon::Rect,
    Icon::Ellipse,
    Icon::Text,
    Icon::Counter,
    Icon::Pixelate,
    Icon::Undo,
    Icon::Redo,
    Icon::Save,
    Icon::Copy,
    Icon::Close,
    Icon::Check,
    Icon::Alert,
    Icon::Folder,
    Icon::Monitor,
    Icon::File,
    Icon::Search,
    Icon::Window,
    Icon::Contrast,
    Icon::Power,
    Icon::Clock,
    Icon::WinLogo,
    Icon::Area,
    Icon::Video,
    Icon::Stop,
    Icon::Pause,
    Icon::Play,
    Icon::Trash,
    Icon::Chevron,
    Icon::SkipBack,
    Icon::SkipFwd,
    Icon::Download,
    Icon::Camera,
    Icon::ChevronRight,
    Icon::Keyboard,
    Icon::Edit,
    Icon::Mirror,
    Icon::RotateCcw,
    Icon::RotateCw,
    Icon::FlipH,
    Icon::FlipV,
    Icon::Resize,
    Icon::Eyedropper,
    Icon::ZoomIn,
    Icon::ZoomOut,
    Icon::Fit,
    Icon::Lock,
    Icon::Unlock,
    Icon::Duplicate,
    Icon::TextScan,
];

/// (path data, filled?)
fn def(icon: Icon) -> &'static [(&'static str, bool)] {
    match icon {
        Icon::Crop => &[("M6 2v14a2 2 0 0 0 2 2h14", false), ("M18 22V8a2 2 0 0 0-2-2H2", false)],
        Icon::Select => &[("M4.5 3.5l6.6 16.2 2.4-6.8 6.8-2.4z", false), ("M13.9 13.9l5.4 5.4", false)],
        Icon::Pen => &[
            ("M16.6 3.9a2.2 2.2 0 0 1 3.1 3.1L7.6 19.1 3 20.6l1.5-4.6z", false),
            ("M14.6 5.9l3.1 3.1", false),
        ],
        Icon::Highlighter => &[
            ("M9 11l-6 6v3h9l3-3", false),
            ("M22 12l-4.6 4.6a2 2 0 0 1-2.8 0l-5.2-5.2a2 2 0 0 1 0-2.8L14 4", false),
        ],
        Icon::Arrow => &[("M5.5 18.5L18 6", false), ("M8.5 6H18v9.5", false)],
        Icon::Line => &[("M5 19L19 5", false)],
        Icon::Rect => &[("M5 4.5h14a2 2 0 0 1 2 2v11a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-11a2 2 0 0 1 2-2z", false)],
        Icon::Ellipse => &[("M3 12a9 8 0 0 1 18 0a9 8 0 0 1-18 0z", false)],
        Icon::Text => &[("M5 7.5V5h14v2.5", false), ("M12 5v14", false), ("M9 19h6", false)],
        Icon::Counter => &[("M3 12a9 9 0 0 1 18 0a9 9 0 0 1-18 0z", false), ("M10 9.6l2.4-1.8v8.4", false)],
        Icon::Pixelate => &[
            ("M3 3h18v18H3z", false),
            ("M3 3h6v6H3z", true),
            ("M15 3h6v6h-6z", true),
            ("M9 9h6v6H9z", true),
            ("M3 15h6v6H3z", true),
            ("M15 15h6v6h-6z", true),
        ],
        Icon::Undo => &[("M9 14L4 9l5-5", false), ("M4 9h10.5a5.5 5.5 0 0 1 0 11H11", false)],
        Icon::Redo => &[("M15 14l5-5-5-5", false), ("M20 9H9.5a5.5 5.5 0 0 0 0 11H13", false)],
        Icon::Save => &[("M12 3.5v11.5", false), ("M7 10.5l5 5 5-5", false), ("M4.5 20.5h15", false)],
        Icon::Copy => &[
            ("M10 8h10a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H10a2 2 0 0 1-2-2V10a2 2 0 0 1 2-2z", false),
            ("M4 16a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2", false),
        ],
        Icon::Close => &[("M6 6l12 12", false), ("M18 6L6 18", false)],
        Icon::Check => &[("M5 12.5l4.5 4.5L19 7.5", false)],
        Icon::Alert => &[("M12 3.5L2.5 20h19z", false), ("M12 9.5v4.5", false), ("M12 17.2v.3", false)],
        Icon::Folder => &[(
            "M3 7a2 2 0 0 1 2-2h4l2 2.5h8a2 2 0 0 1 2 2V17a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z",
            false,
        )],
        Icon::Monitor => &[
            ("M4.5 4h15A1.5 1.5 0 0 1 21 5.5v10a1.5 1.5 0 0 1-1.5 1.5h-15A1.5 1.5 0 0 1 3 15.5v-10A1.5 1.5 0 0 1 4.5 4z", false),
            ("M12 17v3.5", false),
            ("M8.5 20.5h7", false),
        ],
        Icon::File => &[
            ("M13.5 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8.5z", false),
            ("M13.5 3v5.5H19", false),
        ],
        Icon::Search => &[("M10.5 3.5a7 7 0 1 1 0 14a7 7 0 1 1 0-14z", false), ("M15.6 15.6L20.5 20.5", false)],
        Icon::Window => &[
            ("M4.5 4h15A1.5 1.5 0 0 1 21 5.5v13a1.5 1.5 0 0 1-1.5 1.5h-15A1.5 1.5 0 0 1 3 18.5v-13A1.5 1.5 0 0 1 4.5 4z", false),
            ("M3 8.5h18", false),
        ],
        Icon::Contrast => &[("M12 3a9 9 0 1 1 0 18a9 9 0 1 1 0-18z", false), ("M12 3a9 9 0 0 1 0 18z", true)],
        Icon::Power => &[("M12 3v8.5", false), ("M7.4 6.6a7.5 7.5 0 1 0 9.2 0", false)],
        Icon::Clock => &[("M12 3a9 9 0 1 1 0 18a9 9 0 1 1 0-18z", false), ("M12 7.5V12l3 2", false)],
        Icon::TextScan => &[
            ("M4 8V5.5A1.5 1.5 0 0 1 5.5 4H8", false),
            ("M16 4h2.5A1.5 1.5 0 0 1 20 5.5V8", false),
            ("M20 16v2.5a1.5 1.5 0 0 1-1.5 1.5H16", false),
            ("M8 20H5.5A1.5 1.5 0 0 1 4 18.5V16", false),
            ("M8.5 9h7", false),
            ("M8.5 12h7", false),
            ("M8.5 15h4.5", false),
        ],
        Icon::Area => &[
            ("M4 8V5a1 1 0 0 1 1-1h3", false),
            ("M16 4h3a1 1 0 0 1 1 1v3", false),
            ("M20 16v3a1 1 0 0 1-1 1h-3", false),
            ("M8 20H5a1 1 0 0 1-1-1v-3", false),
            ("M11 4h2", false),
            ("M11 20h2", false),
            ("M4 11v2", false),
            ("M20 11v2", false),
        ],
        Icon::Video => &[
            ("M4.5 6h9A1.5 1.5 0 0 1 15 7.5v9a1.5 1.5 0 0 1-1.5 1.5h-9A1.5 1.5 0 0 1 3 16.5v-9A1.5 1.5 0 0 1 4.5 6z", false),
            ("M15 10.5l5.2-3.1a.5.5 0 0 1 .8.4v8.4a.5.5 0 0 1-.8.4L15 13.5", false),
        ],
        Icon::Camera => &[
            ("M4.5 7.5h2.7l1.6-2.2h6.4l1.6 2.2h2.7A1.5 1.5 0 0 1 21 9v8.5a1.5 1.5 0 0 1-1.5 1.5h-15A1.5 1.5 0 0 1 3 17.5V9a1.5 1.5 0 0 1 1.5-1.5z", false),
            ("M15.5 13a3.5 3.5 0 1 1-7 0a3.5 3.5 0 1 1 7 0z", false),
        ],
        Icon::Stop => &[("M8.5 6.5h7a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2h-7a2 2 0 0 1-2-2v-7a2 2 0 0 1 2-2z", true)],
        Icon::Pause => &[("M7.5 6h1.5v12H7.5z", true), ("M15 6h1.5v12H15z", true)],
        Icon::Play => &[("M8.5 6.2v11.6a.8.8 0 0 0 1.2.7l9.2-5.8a.8.8 0 0 0 0-1.4L9.7 5.5a.8.8 0 0 0-1.2.7z", true)],
        Icon::Trash => &[
            ("M4.5 7h15", false),
            ("M9.5 7V4.5h5V7", false),
            ("M6.5 7l.8 11.6A1.5 1.5 0 0 0 8.8 20h6.4a1.5 1.5 0 0 0 1.5-1.4L17.5 7", false),
            ("M10.2 10.5v6", false),
            ("M13.8 10.5v6", false),
        ],
        Icon::Chevron => &[("M7.5 10l4.5 4.5 4.5-4.5", false)],
        Icon::ChevronRight => &[("M10 7.5l4.5 4.5-4.5 4.5", false)],
        Icon::Keyboard => &[
            ("M4.5 6.5h15A1.5 1.5 0 0 1 21 8v8a1.5 1.5 0 0 1-1.5 1.5h-15A1.5 1.5 0 0 1 3 16V8a1.5 1.5 0 0 1 1.5-1.5z", false),
            ("M7 10h.01M10.33 10h.01M13.67 10h.01M17 10h.01M7 12.75h.01M17 12.75h.01", false),
            ("M10 14h4", false),
        ],
        Icon::SkipBack => &[("M6.5 6v12", false), ("M18 6.8v10.4a.7.7 0 0 1-1.1.6l-7.6-5.2a.7.7 0 0 1 0-1.2l7.6-5.2a.7.7 0 0 1 1.1.6z", true)],
        Icon::SkipFwd => &[("M17.5 6v12", false), ("M6 6.8v10.4a.7.7 0 0 0 1.1.6l7.6-5.2a.7.7 0 0 0 0-1.2L7.1 6.2A.7.7 0 0 0 6 6.8z", true)],
        Icon::WinLogo => &[
            ("M3 3h8v8H3z", true),
            ("M13 3h8v8h-8z", true),
            ("M3 13h8v8H3z", true),
            ("M13 13h8v8h-8z", true),
        ],
        Icon::Download => &[
            ("M12 3v12", false),
            ("M7 11l5 5 5-5", false),
            ("M5 20h14", false),
        ],
        Icon::Edit => &[
            ("M11 4H5a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2h13a2 2 0 0 0 2-2v-6", false),
            ("M18.5 2.5a2.1 2.1 0 0 1 3 3L12 15l-4 1 1-4z", false),
        ],
        // Dashed axis like the draggable one on the canvas, so it reads apart from Flip H.
        Icon::Mirror => &[
            ("M12 2.5v2", false),
            ("M12 7.5v3", false),
            ("M12 13.5v3", false),
            ("M12 19.5v2", false),
            ("M3.5 6.5h5.5v11H3.5z", true),
            ("M15 6.5h5.5v11H15z", false),
        ],
        Icon::RotateCcw => &[
            ("M3.5 12a8.5 8.5 0 1 0 2.6-6.1L3.5 8.5", false),
            ("M3.5 3.5v5h5", false),
        ],
        Icon::RotateCw => &[
            ("M20.5 12a8.5 8.5 0 1 1-2.6-6.1L20.5 8.5", false),
            ("M20.5 3.5v5h-5", false),
        ],
        Icon::FlipH => &[
            ("M12 3v18", false),
            ("M8.5 7.5L3.5 12l5 4.5z", false),
            ("M15.5 7.5L20.5 12l-5 4.5z", true),
        ],
        Icon::FlipV => &[
            ("M3 12h18", false),
            ("M7.5 8.5L12 3.5l4.5 5z", false),
            ("M7.5 15.5L12 20.5l4.5-5z", true),
        ],
        Icon::Resize => &[
            ("M14.5 4h5.5v5.5", false),
            ("M20 4l-6 6", false),
            ("M9.5 20H4v-5.5", false),
            ("M4 20l6-6", false),
        ],
        Icon::Eyedropper => &[
            ("M19.5 4.5a2.2 2.2 0 0 0-3.1 0L13 7.9l3.1 3.1 3.4-3.4a2.2 2.2 0 0 0 0-3.1z", true),
            ("M11.5 6.5l6 6", false),
            ("M13 10.5L6.5 17 4 20l3-2.5 6.5-6.5", false),
        ],
        Icon::ZoomIn => &[
            ("M10.5 3.5a7 7 0 1 1 0 14a7 7 0 1 1 0-14z", false),
            ("M15.8 15.8L20.8 20.8", false),
            ("M7 10.5h7", false),
            ("M10.5 7v7", false),
        ],
        Icon::ZoomOut => &[
            ("M10.5 3.5a7 7 0 1 1 0 14a7 7 0 1 1 0-14z", false),
            ("M15.8 15.8L20.8 20.8", false),
            ("M7 10.5h7", false),
        ],
        Icon::Fit => &[
            ("M4 9V5a1 1 0 0 1 1-1h4", false),
            ("M15 4h4a1 1 0 0 1 1 1v4", false),
            ("M20 15v4a1 1 0 0 1-1 1h-4", false),
            ("M9 20H5a1 1 0 0 1-1-1v-4", false),
            ("M9 9h6v6H9z", false),
        ],
        Icon::Lock => &[
            ("M6 11h12a1.5 1.5 0 0 1 1.5 1.5v7A1.5 1.5 0 0 1 18 21H6a1.5 1.5 0 0 1-1.5-1.5v-7A1.5 1.5 0 0 1 6 11z", false),
            ("M8 11V7.5a4 4 0 0 1 8 0V11", false),
        ],
        Icon::Unlock => &[
            ("M6 11h12a1.5 1.5 0 0 1 1.5 1.5v7A1.5 1.5 0 0 1 18 21H6a1.5 1.5 0 0 1-1.5-1.5v-7A1.5 1.5 0 0 1 6 11z", false),
            ("M8 11V7.5a4 4 0 0 1 7.6-1.7", false),
        ],
        Icon::Duplicate => &[
            ("M9 9h10a1.5 1.5 0 0 1 1.5 1.5v9A1.5 1.5 0 0 1 19 21H9a1.5 1.5 0 0 1-1.5-1.5v-9A1.5 1.5 0 0 1 9 9z", false),
            ("M5 15H4.5A1.5 1.5 0 0 1 3 13.5v-9A1.5 1.5 0 0 1 4.5 3h9A1.5 1.5 0 0 1 15 4.5V5", false),
            ("M14 12.5v5", false),
            ("M11.5 15h5", false),
        ],
    }
}

pub struct IconSet {
    geoms: Vec<(Icon, Vec<(ID2D1Geometry, bool)>)>,
}

impl IconSet {
    pub fn build(factory: &ID2D1Factory1) -> Result<IconSet> {
        let mut geoms = Vec::new();
        for icon in ALL {
            let mut parts = Vec::new();
            for (d, filled) in def(icon) {
                let g = unsafe {
                    let g = factory.CreatePathGeometry()?;
                    let sink = g.Open()?;
                    sink.SetFillMode(D2D1_FILL_MODE_WINDING);
                    parse_svg_path(d, &sink);
                    sink.Close()?;
                    g.cast::<ID2D1Geometry>()?
                };
                parts.push((g, *filled));
            }
            geoms.push((icon, parts));
        }
        Ok(IconSet { geoms })
    }

    pub fn draw(&self, g: &Gfx, icon: Icon, center: Pt, size: f32, c: Color) {
        let Some((_, parts)) = self.geoms.iter().find(|(i, _)| *i == icon) else { return };
        let k = size / 24.0;
        unsafe {
            let mut prev = Matrix3x2::identity();
            g.ctx.GetTransform(&mut prev);
            let local = Matrix3x2 {
                M11: k,
                M12: 0.0,
                M21: 0.0,
                M22: k,
                M31: center.x - size * 0.5,
                M32: center.y - size * 0.5,
            };
            g.ctx.SetTransform(&(local * prev));
            // Solid glyphs (the Windows logo) are filled only, so their gaps stay open.
            let solid = icon == Icon::WinLogo;
            for (geom, filled) in parts {
                if *filled {
                    g.fill_geom(geom, c);
                }
                if !solid {
                    g.stroke_geom(geom, 1.75, c);
                }
            }
            g.ctx.SetTransform(&prev);
        }
    }
}

// ------------------------------------------------------------------ SVG path parsing

struct Tok<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Tok<'a> {
    fn skip(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b',' | b'\n' | b'\t' | b'\r') {
            self.i += 1;
        }
    }
    fn peek_cmd(&mut self) -> Option<u8> {
        self.skip();
        let c = *self.s.get(self.i)?;
        c.is_ascii_alphabetic().then_some(c)
    }
    fn at_end(&mut self) -> bool {
        self.skip();
        self.i >= self.s.len()
    }
    fn num(&mut self) -> f32 {
        self.skip();
        let start = self.i;
        let s = self.s;
        if self.i < s.len() && (s[self.i] == b'-' || s[self.i] == b'+') {
            self.i += 1;
        }
        let mut seen_dot = false;
        while self.i < s.len() {
            let c = s[self.i];
            if c.is_ascii_digit() {
                self.i += 1;
            } else if c == b'.' && !seen_dot {
                seen_dot = true;
                self.i += 1;
            } else if (c == b'e' || c == b'E') && self.i > start {
                self.i += 1;
                if self.i < s.len() && (s[self.i] == b'-' || s[self.i] == b'+') {
                    self.i += 1;
                }
            } else {
                break;
            }
        }
        std::str::from_utf8(&s[start..self.i]).ok().and_then(|t| t.parse().ok()).unwrap_or(0.0)
    }
    fn flag(&mut self) -> bool {
        self.skip();
        let c = self.s.get(self.i).copied().unwrap_or(b'0');
        self.i += 1;
        c == b'1'
    }
}

fn v(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

/// Supports M L H V C Q A Z (absolute and relative).
fn parse_svg_path(d: &str, sink: &ID2D1GeometrySink) {
    let mut t = Tok { s: d.as_bytes(), i: 0 };
    let mut cmd = b'M';
    let (mut cx, mut cy) = (0.0f32, 0.0f32);
    let (mut sx, mut sy) = (0.0f32, 0.0f32);
    let mut open = false;
    unsafe {
        loop {
            if let Some(c) = t.peek_cmd() {
                cmd = c;
                t.i += 1;
            } else if t.at_end() {
                break;
            }
            let rel = cmd.is_ascii_lowercase();
            let (ox, oy) = if rel { (cx, cy) } else { (0.0, 0.0) };
            match cmd.to_ascii_uppercase() {
                b'M' => {
                    let (x, y) = (t.num() + ox, t.num() + oy);
                    if open {
                        sink.EndFigure(D2D1_FIGURE_END_OPEN);
                    }
                    sink.BeginFigure(v(x, y), D2D1_FIGURE_BEGIN_FILLED);
                    open = true;
                    (cx, cy, sx, sy) = (x, y, x, y);
                    cmd = if rel { b'l' } else { b'L' };
                }
                b'Z' => {
                    if open {
                        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                        open = false;
                    }
                    (cx, cy) = (sx, sy);
                    // A command must follow Z; guard against malformed data looping forever.
                    if t.peek_cmd().is_none() {
                        break;
                    }
                }
                other => {
                    if !open {
                        sink.BeginFigure(v(cx, cy), D2D1_FIGURE_BEGIN_FILLED);
                        open = true;
                        (sx, sy) = (cx, cy);
                    }
                    match other {
                        b'L' => {
                            (cx, cy) = (t.num() + ox, t.num() + oy);
                            sink.AddLine(v(cx, cy));
                        }
                        b'H' => {
                            cx = t.num() + ox;
                            sink.AddLine(v(cx, cy));
                        }
                        b'V' => {
                            cy = t.num() + oy;
                            sink.AddLine(v(cx, cy));
                        }
                        b'C' => {
                            let p1 = v(t.num() + ox, t.num() + oy);
                            let p2 = v(t.num() + ox, t.num() + oy);
                            (cx, cy) = (t.num() + ox, t.num() + oy);
                            sink.AddBezier(&D2D1_BEZIER_SEGMENT { point1: p1, point2: p2, point3: v(cx, cy) });
                        }
                        b'Q' => {
                            let p1 = v(t.num() + ox, t.num() + oy);
                            (cx, cy) = (t.num() + ox, t.num() + oy);
                            sink.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT { point1: p1, point2: v(cx, cy) });
                        }
                        b'A' => {
                            let rx = t.num();
                            let ry = t.num();
                            let rot = t.num();
                            let large = t.flag();
                            let sweep = t.flag();
                            (cx, cy) = (t.num() + ox, t.num() + oy);
                            sink.AddArc(&D2D1_ARC_SEGMENT {
                                point: v(cx, cy),
                                size: D2D_SIZE_F { width: rx, height: ry },
                                rotationAngle: rot,
                                sweepDirection: if sweep {
                                    D2D1_SWEEP_DIRECTION_CLOCKWISE
                                } else {
                                    D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE
                                },
                                arcSize: if large { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL },
                            });
                        }
                        _ => break, // unsupported command
                    }
                }
            }
        }
        if open {
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
        }
    }
}
