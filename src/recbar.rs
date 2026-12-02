//! Controls shown while a screen recording runs: a small bar next to the recorded area (Stop,
//! Pause / Resume, time and size, Discard) and a thin border around the area. Both are separate
//! topmost windows that never take focus, so the recorded app keeps it, and both are excluded
//! from screen capture, so they never show up in the recording.
//!
//! The bar sits under the area like the snip toolbar (above it when there's no room, inside at
//! the bottom when the area fills the monitor). Discard needs a second click.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use windows::core::{w, PCWSTR, Result};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, ValidateRect, PAINTSTRUCT};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{Align, Gfx, Surface, W_MEDIUM, W_SEMIBOLD};
use crate::icons::Icon;
use crate::theme::{self, ACCENT};
use crate::util::{hiword, loword, Color, Pt, Rect};

const TIMER_CONFIRM: usize = 1;
const CONFIRM_MS: u32 = 3000;

/// Border state for `border_proc` (one recording at a time).
static PAUSED: AtomicBool = AtomicBool::new(false);
/// Dash length in pixels (scaled), for the paused border.
static DASH: AtomicU32 = AtomicU32::new(6);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum B {
    Stop,
    /// Pause while recording, Resume while paused.
    Pause,
    Discard,
}

/// What the app should do after a bar event.
pub enum RecAction {
    None,
    Stop,
    Pause,
    Resume,
    Discard,
}

pub struct RecUi {
    bar: HWND,
    surface: Option<Surface>,
    borders: Vec<HWND>,
    pub visible: bool,
    /// Recorded area, its monitor and work area, screen coordinates.
    region: Rect,
    monitor: Rect,
    work: Rect,
    scale: f32,
    paused: bool,
    confirm: bool,
    hover: Option<B>,
    pressed: Option<B>,
    tracking: bool,
    elapsed_ms: u64,
    bytes: u64,
    /// Layout in window coordinates: the panel, the buttons (wide = with a label), the status
    /// slot and the separators.
    panel: Rect,
    items: Vec<(B, Rect, bool)>,
    status: Rect,
    seps: Vec<f32>,
    drawn: Option<u64>,
}

/// Window procedure of the border strips: paints a solid (recording) or dashed (paused) line.
pub unsafe extern "system" fn border_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let paused = PAUSED.load(Ordering::Relaxed);
            let color = if paused { theme::WARN } else { theme::ERROR };
            let brush = CreateSolidBrush(colorref(color));
            if paused {
                // Dashes along the long side; the gaps are the transparent color key.
                let key = CreateSolidBrush(KEY);
                FillRect(hdc, &rc, key);
                let _ = DeleteObject(key.into());
                let dash = DASH.load(Ordering::Relaxed).max(2) as i32;
                let gap = (dash * 2 / 3).max(2);
                let horizontal = rc.right - rc.left >= rc.bottom - rc.top;
                let len = if horizontal { rc.right } else { rc.bottom };
                let mut p = 0;
                while p < len {
                    let r = if horizontal {
                        RECT { left: p, top: 0, right: (p + dash).min(len), bottom: rc.bottom }
                    } else {
                        RECT { left: 0, top: p, right: rc.right, bottom: (p + dash).min(len) }
                    };
                    FillRect(hdc, &r, brush);
                    p += dash + gap;
                }
            } else {
                FillRect(hdc, &rc, brush);
            }
            let _ = DeleteObject(brush.into());
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_CLOSE => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Color key of the border windows: pixels of this color are see-through (the dash gaps).
const KEY: COLORREF = COLORREF(0x00FF00FF);

fn colorref(c: Color) -> COLORREF {
    let to = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    COLORREF(to(c.r) | (to(c.g) << 8) | (to(c.b) << 16))
}

/// "1:05.3" (hours once past an hour: "1:02:03").
pub fn fmt_time(ms: u64) -> String {
    let t = ms / 100;
    let (tenths, secs) = (t % 10, t / 10);
    let (m, s) = (secs / 60, secs % 60);
    if m >= 60 {
        format!("{}:{:02}:{:02}", m / 60, m % 60, s)
    } else {
        format!("{m}:{s:02}.{tenths}")
    }
}

pub fn fmt_size(bytes: u64) -> String {
    let mb = bytes as f64 / 1_048_576.0;
    if mb < 100.0 {
        format!("{mb:.1} MB")
    } else if mb < 1024.0 {
        format!("{mb:.0} MB")
    } else {
        format!("{:.2} GB", mb / 1024.0)
    }
}

impl RecUi {
    /// Creates the (hidden) windows. `bar_class` must forward to `handle`; `border_class` must
    /// use `border_proc`.
    pub fn new(g: &Gfx, bar_class: PCWSTR, border_class: PCWSTR, hinst: HINSTANCE) -> Result<RecUi> {
        unsafe {
            let bar = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                bar_class,
                w!("Clack recording"),
                WS_POPUP,
                0,
                0,
                8,
                8,
                None,
                None,
                Some(hinst),
                None,
            )?;
            let _ = SetWindowDisplayAffinity(bar, WDA_EXCLUDEFROMCAPTURE);
            let surface = Some(Surface::new(g, bar, 8, 8)?);
            let mut borders = Vec::new();
            for _ in 0..4 {
                let h = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
                    border_class,
                    w!("Clack recording border"),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    Some(hinst),
                    None,
                )?;
                let _ = SetLayeredWindowAttributes(h, KEY, 255, LWA_ALPHA | LWA_COLORKEY);
                let _ = SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
                borders.push(h);
            }
            Ok(RecUi {
                bar,
                surface,
                borders,
                visible: false,
                region: Rect::default(),
                monitor: Rect::default(),
                work: Rect::default(),
                scale: 1.0,
                paused: false,
                confirm: false,
                hover: None,
                pressed: None,
                tracking: false,
                elapsed_ms: 0,
                bytes: 0,
                panel: Rect::default(),
                items: Vec::new(),
                status: Rect::default(),
                seps: Vec::new(),
                drawn: None,
            })
        }
    }

    /// Shows the border and the bar for a recording of `region` (screen coordinates).
    pub fn show(&mut self, g: &Gfx, region: Rect, monitor: Rect, work: Rect, scale: f32) {
        self.region = region;
        self.monitor = monitor;
        self.work = work;
        self.scale = scale;
        self.paused = false;
        self.confirm = false;
        self.hover = None;
        self.pressed = None;
        self.elapsed_ms = 0;
        self.bytes = 0;
        PAUSED.store(false, Ordering::Relaxed);
        DASH.store((6.0 * scale).round() as u32, Ordering::Relaxed);
        self.place_borders();
        self.relayout(g);
        self.visible = true;
        unsafe {
            for h in &self.borders {
                let _ = ShowWindow(*h, SW_SHOWNOACTIVATE);
            }
            let _ = ShowWindow(self.bar, SW_SHOWNOACTIVATE);
        }
    }

    pub fn hide(&mut self, g: &Gfx) {
        if !self.visible {
            return;
        }
        self.visible = false;
        unsafe {
            let _ = KillTimer(Some(self.bar), TIMER_CONFIRM);
            if self.pressed.is_some() {
                let _ = ReleaseCapture();
            }
            let _ = ShowWindow(self.bar, SW_HIDE);
            for h in &self.borders {
                let _ = ShowWindow(*h, SW_HIDE);
            }
        }
        if let Some(sf) = &mut self.surface {
            sf.trim(g);
        }
        self.drawn = None;
    }

    /// Recording time and size from the recorder; repaints only when the text changes.
    pub fn update(&mut self, g: &Gfx, elapsed_ms: u64, bytes: u64) {
        self.elapsed_ms = elapsed_ms;
        self.bytes = bytes;
        if self.visible {
            self.paint(g);
        }
    }

    pub fn set_paused(&mut self, g: &Gfx, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        PAUSED.store(paused, Ordering::Relaxed);
        unsafe {
            for h in &self.borders {
                let _ = InvalidateRect(Some(*h), None, true);
            }
        }
        self.relayout(g);
    }

    /// The four strips just outside the area (inside the monitor when the area touches its edge).
    fn place_borders(&self) {
        let s = self.scale;
        let t = (2.0 * s).round().max(2.0);
        let gap = (2.0 * s).round();
        let o = self.region.inflate(gap + t).intersect(&self.monitor).unwrap_or(self.region);
        let strips = [
            Rect::new(o.x0, o.y0, o.x1, o.y0 + t),
            Rect::new(o.x0, o.y1 - t, o.x1, o.y1),
            Rect::new(o.x0, o.y0 + t, o.x0 + t, o.y1 - t),
            Rect::new(o.x1 - t, o.y0 + t, o.x1, o.y1 - t),
        ];
        for (h, r) in self.borders.iter().zip(strips) {
            unsafe {
                let _ = SetWindowPos(
                    *h,
                    Some(HWND_TOPMOST),
                    r.x0 as i32,
                    r.y0 as i32,
                    r.w().max(1.0) as i32,
                    r.h().max(1.0) as i32,
                    SWP_NOACTIVATE,
                );
                let _ = InvalidateRect(Some(*h), None, true);
            }
        }
    }

    /// Lays the bar out for the current state, moves and resizes its window, repaints.
    fn relayout(&mut self, g: &Gfx) {
        let s = self.scale;
        let m = (8.0 * s).round(); // window margin around the panel (room for its shadow)
        let btn = (34.0 * s).round();
        let gap = (2.0 * s).round();
        let pad = (6.0 * s).round();
        let sep = (13.0 * s).round();
        let fs = 13.0 * s;
        let wide = |label: &str| (btn + g.measure(label, fs, W_SEMIBOLD).0 + 10.0 * s).round();

        let mut seq: Vec<(Option<(B, bool)>, f32)> = Vec::new(); // None = separator / status
        if self.paused {
            seq.push((Some((B::Pause, true)), wide("Resume")));
            seq.push((Some((B::Stop, false)), btn));
        } else {
            seq.push((Some((B::Stop, true)), wide("Stop")));
            seq.push((Some((B::Pause, false)), btn));
        }
        let time_w = g.measure("00:00.0", fs, W_SEMIBOLD).0.ceil();
        let size_w = g.measure("000.0 MB", fs, W_MEDIUM).0.ceil();
        let lead = if self.paused { 12.0 * s + 8.0 * s + g.measure("Paused", fs, W_SEMIBOLD).0.ceil() + 8.0 * s } else { 10.0 * s + 8.0 * s };
        let status_w = (4.0 * s + lead + time_w + 10.0 * s + size_w + 8.0 * s).round();
        let discard_w = if self.confirm { wide("Discard?") } else { btn };

        let width = pad * 2.0 + seq.iter().map(|(_, w)| *w).sum::<f32>() + gap * 2.0 + sep + gap + status_w + gap + sep + gap + discard_w;
        let height = btn + pad * 2.0;
        let (ww, wh) = (width + 2.0 * m, height + 2.0 * m);

        // Under the area, else above it, else inside at the bottom (whole monitor).
        let off = (2.0 * s).round().max(2.0) + (2.0 * s).round() + (8.0 * s).round();
        let work = self.work;
        let below = self.region.y1 + off;
        let above = self.region.y0 - off - height;
        let py = if below + height <= work.y1 - 4.0 * s {
            below
        } else if above >= work.y0 + 4.0 * s {
            above
        } else {
            self.region.y1.min(work.y1) - (16.0 * s).round() - height
        };
        let px = (self.region.cx() - width * 0.5).round().clamp(work.x0 + 4.0 * s, (work.x1 - 4.0 * s - width).max(work.x0));
        let win = Rect::xywh(px - m, py.round() - m, ww, wh);

        // Window-local layout.
        self.panel = Rect::xywh(m, m, width, height);
        self.items.clear();
        self.seps.clear();
        let (mut x, y) = (m + pad, m + pad);
        for (i, (it, w)) in seq.into_iter().enumerate() {
            if let Some((b, is_wide)) = it {
                self.items.push((b, Rect::xywh(x, y, w, btn), is_wide));
            }
            x += w + if i == 0 { gap } else { 0.0 };
        }
        x += gap;
        self.seps.push((x + sep * 0.5 - gap * 0.5).round() + 0.5);
        x += sep + gap;
        self.status = Rect::xywh(x, y, status_w, btn);
        x += status_w + gap;
        self.seps.push((x + sep * 0.5 - gap * 0.5).round() + 0.5);
        x += sep + gap;
        self.items.push((B::Discard, Rect::xywh(x, y, discard_w, btn), self.confirm));

        unsafe {
            let _ = SetWindowPos(
                self.bar,
                Some(HWND_TOPMOST),
                win.x0 as i32,
                win.y0 as i32,
                win.w() as i32,
                win.h() as i32,
                SWP_NOACTIVATE,
            );
        }
        if let Some(sf) = &mut self.surface {
            let _ = sf.resize(g, win.w() as u32, win.h() as u32);
        }
        self.drawn = None;
        self.paint(g);
    }

    fn hit(&self, p: Pt) -> Option<B> {
        self.items.iter().find(|(_, r, _)| r.contains(p)).map(|(b, _, _)| *b)
    }

    fn paint(&mut self, g: &Gfx) {
        let time = fmt_time(self.elapsed_ms);
        let size = fmt_size(self.bytes);
        let mut h = DefaultHasher::new();
        (self.paused, self.confirm, self.hover, self.pressed, &time, &size, self.items.len()).hash(&mut h);
        (self.panel.w() as i32, self.panel.h() as i32).hash(&mut h);
        let key = h.finish();
        if self.drawn == Some(key) {
            return;
        }
        let Some(mut sf) = self.surface.take() else { return };
        if sf.begin(g).is_ok() {
            g.clear(Color::hexa(0, 0.0));
            self.draw(g, &time, &size);
            match sf.end(g) {
                Ok(()) => self.drawn = Some(key),
                Err(e) => crate::app::report_error(&format!("Drawing failed: {e}")),
            }
        }
        self.surface = Some(sf);
    }

    fn draw(&self, g: &Gfx, time: &str, size: &str) {
        let s = self.scale;
        let rad = 11.0 * s;
        g.shadow(self.panel, rad, 6.0 * s, 0.35, 2.0 * s);
        g.fill_rrect(self.panel, rad, theme::PANEL);
        g.stroke_rrect(self.panel.inflate(-0.5), rad - 0.5, 1.0, theme::PANEL_BORDER);
        for x in &self.seps {
            g.line(Pt::new(*x, self.panel.y0 + 12.0 * s), Pt::new(*x, self.panel.y1 - 12.0 * s), 1.0, theme::SEPARATOR);
        }
        let brad = 7.0 * s;
        let white = Color::hex(0xFFFFFF);
        for (b, r, wide) in &self.items {
            let hovered = self.hover == Some(*b);
            let pressed = self.pressed == Some(*b) && hovered;
            let icon = match b {
                B::Stop => Icon::Stop,
                B::Pause if self.paused => Icon::Play,
                B::Pause => Icon::Pause,
                B::Discard => Icon::Trash,
            };
            if *wide {
                let base = if *b == B::Discard { theme::ERROR } else { ACCENT };
                let bg = if pressed {
                    base.alpha(0.85)
                } else if hovered && *b != B::Discard {
                    theme::ACCENT_HOVER
                } else {
                    base
                };
                g.fill_rrect(*r, brad, bg);
                g.icon(icon, Pt::new(r.x0 + 17.0 * s, r.cy()), 17.0 * s, white);
                let label = match b {
                    B::Stop => "Stop",
                    B::Pause => "Resume",
                    B::Discard => "Discard?",
                };
                g.text(label, Rect::new(r.x0 + 30.0 * s, r.y0, r.x1, r.y1), 13.0 * s, W_SEMIBOLD, white, Align::Left);
            } else {
                if pressed {
                    g.fill_rrect(*r, brad, theme::PRESSED);
                } else if hovered {
                    g.fill_rrect(*r, brad, theme::HOVER);
                }
                g.icon(icon, r.center(), 17.0 * s, theme::TEXT);
            }
        }

        // Status: red dot (or amber pause mark + "Paused"), time, size.
        let st = self.status;
        let fs = 13.0 * s;
        let mut x = st.x0 + 4.0 * s;
        if self.paused {
            g.icon(Icon::Pause, Pt::new(x + 6.0 * s, st.cy()), 14.0 * s, theme::WARN);
            x += 12.0 * s + 8.0 * s;
            let pw = g.measure("Paused", fs, W_SEMIBOLD).0.ceil();
            g.text("Paused", Rect::new(x, st.y0, x + pw + 2.0, st.y1), fs, W_SEMIBOLD, theme::WARN, Align::Left);
            x += pw + 8.0 * s;
        } else {
            g.fill_circle(Pt::new(x + 5.0 * s, st.cy()), 5.0 * s, theme::ERROR);
            x += 10.0 * s + 8.0 * s;
        }
        let time_w = g.measure("00:00.0", fs, W_SEMIBOLD).0.ceil();
        g.text(time, Rect::new(x, st.y0, x + time_w + 2.0, st.y1), fs, W_SEMIBOLD, theme::TEXT, Align::Left);
        x += time_w + 10.0 * s;
        g.text(size, Rect::new(x, st.y0, st.x1, st.y1), fs, W_MEDIUM, theme::TEXT_DIM, Align::Left);
    }

    /// Message for the bar window.
    pub fn handle(&mut self, g: &Gfx, msg: u32, wp: WPARAM, lp: LPARAM) -> (Option<LRESULT>, RecAction) {
        let p = Pt::new(loword(lp.0) as f32, hiword(lp.0) as f32);
        let mut action = RecAction::None;
        let res = match msg {
            WM_PAINT => {
                unsafe {
                    let _ = ValidateRect(Some(self.bar), None);
                }
                if self.visible {
                    self.drawn = None;
                    self.paint(g);
                }
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_SETCURSOR => {
                if loword(lp.0) as u32 == HTCLIENT {
                    let id = if self.hover.is_some() { IDC_HAND } else { IDC_ARROW };
                    unsafe {
                        if let Ok(c) = LoadCursorW(None, id) {
                            SetCursor(Some(c));
                        }
                    }
                    Some(LRESULT(1))
                } else {
                    None
                }
            }
            WM_MOUSEMOVE => {
                if !self.tracking {
                    self.tracking = true;
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.bar,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                }
                let h = self.hit(p);
                if h != self.hover {
                    self.hover = h;
                    self.paint(g);
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                if self.hover.is_some() {
                    self.hover = None;
                    self.paint(g);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                self.pressed = self.hit(p);
                if self.pressed.is_some() {
                    unsafe {
                        SetCapture(self.bar);
                    }
                }
                self.paint(g);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let pressed = self.pressed.take();
                unsafe {
                    let _ = ReleaseCapture();
                }
                if let Some(b) = pressed.filter(|b| self.hit(p) == Some(*b)) {
                    action = self.activate(g, b);
                }
                self.paint(g);
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == TIMER_CONFIRM => {
                unsafe {
                    let _ = KillTimer(Some(self.bar), TIMER_CONFIRM);
                }
                if self.confirm {
                    self.confirm = false;
                    self.relayout(g);
                }
                Some(LRESULT(0))
            }
            WM_CLOSE => Some(LRESULT(0)),
            _ => None,
        };
        (res, action)
    }

    fn activate(&mut self, g: &Gfx, b: B) -> RecAction {
        match b {
            B::Stop => RecAction::Stop,
            B::Pause if self.paused => RecAction::Resume,
            B::Pause => RecAction::Pause,
            B::Discard if self.confirm => RecAction::Discard,
            B::Discard => {
                self.confirm = true;
                unsafe {
                    SetTimer(Some(self.bar), TIMER_CONFIRM, CONFIRM_MS, None);
                }
                self.relayout(g);
                RecAction::None
            }
        }
    }

    /// Harness: lays out and draws the bar for a state into an offscreen image.
    #[cfg(feature = "devtools")]
    pub fn dev_render(g: &Gfx, scale: f32, paused: bool, confirm: bool, hover: bool, elapsed_ms: u64, bytes: u64) -> Result<(Vec<u8>, u32, u32)> {
        let mut ui = RecUi {
            bar: HWND::default(),
            surface: None,
            borders: Vec::new(),
            visible: false,
            region: Rect::xywh(0.0, 0.0, 400.0 * scale, 300.0 * scale),
            monitor: Rect::xywh(0.0, 0.0, 2000.0 * scale, 2000.0 * scale),
            work: Rect::xywh(0.0, 0.0, 2000.0 * scale, 2000.0 * scale),
            scale,
            paused,
            confirm,
            hover: None,
            pressed: None,
            tracking: false,
            elapsed_ms,
            bytes,
            panel: Rect::default(),
            items: Vec::new(),
            status: Rect::default(),
            seps: Vec::new(),
            drawn: None,
        };
        ui.relayout(g);
        if hover {
            ui.hover = ui.items.first().map(|(b, _, _)| *b);
        }
        let (w, h) = ((ui.panel.w() + 2.0 * ui.panel.x0) as u32, (ui.panel.h() + 2.0 * ui.panel.y0) as u32);
        let (time, size) = (fmt_time(elapsed_ms), fmt_size(bytes));
        let px = g.render_offscreen(w, h, || {
            g.fill_rect(Rect::xywh(0.0, 0.0, w as f32, h as f32), Color::hex(0x2A3140));
            ui.draw(g, &time, &size);
        })?;
        Ok((px, w, h))
    }
}

impl Drop for RecUi {
    fn drop(&mut self) {
        self.surface = None;
        unsafe {
            if !self.bar.is_invalid() {
                let _ = DestroyWindow(self.bar);
            }
            for h in &self.borders {
                let _ = DestroyWindow(*h);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_and_size_text() {
        assert_eq!(fmt_time(0), "0:00.0");
        assert_eq!(fmt_time(12_450), "0:12.4");
        assert_eq!(fmt_time(63_800), "1:03.8");
        assert_eq!(fmt_time(3_723_000), "1:02:03");
        assert_eq!(fmt_size(14_890_000), "14.2 MB");
        assert_eq!(fmt_size(500 * 1_048_576), "500 MB");
        assert_eq!(fmt_size(3 * 1_073_741_824 / 2), "1.50 GB");
    }
}
