//! Non-activating status toast: shows save progress, then "Copied to clipboard" (or an
//! error), and fades away. Click it to reveal the file in Explorer.

use std::path::PathBuf;
use std::time::Instant;

use windows::core::{w, Result, HSTRING};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Matrix3x2;

use crate::gfx::{Align, Gfx, Surface, W_REGULAR, W_SEMIBOLD};
use crate::icons::Icon;
use crate::theme;
use crate::util::{ease_out_cubic, Color, Pt, Rect};

const TIMER_ANIM: usize = 1;
const FADE_IN: f32 = 0.16;
const FADE_OUT: f32 = 0.22;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Working,
    Success,
    Waiting,
    Error,
}

pub struct Toast {
    pub hwnd: HWND,
    surface: Option<Surface>,
    visible: bool,
    pub job: u64,
    kind: Kind,
    title: String,
    detail: String,
    hover_detail: String,
    path: Option<PathBuf>,
    progress: f32,
    shown_progress: f32,
    shown_at: Instant,
    final_at: Option<Instant>,
    hold: f32,
    fade_at: Option<Instant>,
    hovering: bool,
    scale: f32,
    anchor: Rect,
    content: Rect,
}

fn secs(t: Instant) -> f32 {
    t.elapsed().as_secs_f32()
}

impl Toast {
    pub fn new(g: &Gfx, hwnd: HWND) -> Result<Toast> {
        Ok(Toast {
            hwnd,
            surface: Some(Surface::new(g, hwnd, 8, 8)?),
            visible: false,
            job: 0,
            kind: Kind::Working,
            title: String::new(),
            detail: String::new(),
            hover_detail: String::new(),
            path: None,
            progress: 0.0,
            shown_progress: 0.0,
            shown_at: Instant::now(),
            final_at: None,
            hold: 1.0,
            fade_at: None,
            hovering: false,
            scale: 1.0,
            anchor: Rect::default(),
            content: Rect::default(),
        })
    }

    /// `anchor` is in screen coordinates (where the toolbar was).
    pub fn show_working(&mut self, g: &Gfx, job: u64, title: &str, detail: &str, anchor: Rect, scale: f32) {
        self.job = job;
        self.kind = Kind::Working;
        self.title = title.into();
        self.detail = detail.into();
        self.hover_detail.clear();
        self.path = None;
        self.progress = 0.0;
        self.shown_progress = 0.0;
        self.final_at = None;
        self.fade_at = None;
        self.anchor = anchor;
        self.scale = scale;
        let was_visible = self.visible;
        if !was_visible {
            self.shown_at = Instant::now();
        }
        self.layout_and_show(g);
    }

    pub fn set_progress(&mut self, job: u64, p: f32) {
        if job == self.job && self.kind == Kind::Working {
            self.progress = self.progress.max(p);
            if p > 0.9 {
                self.detail = "Writing file…".into();
            }
            self.kick();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        &mut self,
        g: &Gfx,
        job: u64,
        kind: Kind,
        title: &str,
        detail: &str,
        hover_detail: &str,
        path: Option<PathBuf>,
        hold: f32,
    ) {
        if job != self.job {
            return;
        }
        self.kind = kind;
        self.title = title.into();
        self.detail = detail.into();
        self.hover_detail = hover_detail.into();
        self.path = path;
        self.progress = 1.0;
        self.hold = hold;
        self.fade_at = None;
        self.final_at = if kind == Kind::Waiting { None } else { Some(Instant::now()) };
        if !self.visible {
            self.shown_at = Instant::now();
        }
        self.layout_and_show(g);
    }

    fn kick(&self) {
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_ANIM, 15, None);
        }
    }

    fn layout_and_show(&mut self, g: &Gfx) {
        let s = self.scale;
        let title_w = g.measure(&self.title, 13.5 * s, W_SEMIBOLD).0;
        let detail_w = g
            .measure(&self.detail, 12.0 * s, W_REGULAR)
            .0
            .max(g.measure(&self.hover_detail, 12.0 * s, W_REGULAR).0);
        let w = (54.0 * s + title_w.max(detail_w) + 20.0 * s).clamp(250.0 * s, 560.0 * s).round();
        let h = (58.0 * s).round();
        let margin = (22.0 * s).round();

        // Center on the anchor, keep inside the work area of its monitor.
        let mut work = Rect::new(-1e6, -1e6, 1e6, 1e6);
        unsafe {
            let rc = RECT {
                left: self.anchor.x0 as i32,
                top: self.anchor.y0 as i32,
                right: self.anchor.x1.max(self.anchor.x0 + 1.0) as i32,
                bottom: self.anchor.y1.max(self.anchor.y0 + 1.0) as i32,
            };
            let mon = MonitorFromRect(&rc, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if GetMonitorInfoW(mon, &mut mi).as_bool() {
                let r = mi.rcWork;
                work = Rect::new(r.left as f32, r.top as f32, r.right as f32, r.bottom as f32).inflate(-8.0 * s);
            }
        }
        let cy = if self.anchor.h() > 0.0 { self.anchor.cy() } else { self.anchor.y0 + h * 0.5 };
        let content = Rect::xywh((self.anchor.cx() - w * 0.5).round(), (cy - h * 0.5).round(), w, h).clamp_into(&work);
        let win = content.inflate(margin);
        self.content = Rect::xywh(margin, margin, w, h);
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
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
        self.render(g);
        if !self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.visible = true;
        }
        self.kick();
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn hide(&mut self, g: &Gfx) {
        if !self.visible {
            return;
        }
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_ANIM);
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.visible = false;
        if let Some(sf) = &mut self.surface {
            sf.trim(g);
        }
    }

    pub fn handle(&mut self, g: &Gfx, msg: u32, wp: WPARAM, _lp: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_TIMER if wp.0 == TIMER_ANIM => {
                self.tick(g);
                Some(LRESULT(0))
            }
            WM_PAINT => {
                // Validate first: `render` may invalidate again to animate.
                unsafe {
                    let _ = ValidateRect(Some(self.hwnd), None);
                }
                self.render(g);
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                if !self.hovering {
                    self.hovering = true;
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    self.fade_at = None;
                    self.kick();
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.hovering = false;
                // Give the user a moment after leaving before fading.
                if let Some(f) = &mut self.final_at {
                    let remaining = (self.hold - secs(*f)).max(0.0);
                    if remaining < 1.0 {
                        *f = Instant::now() - std::time::Duration::from_secs_f32((self.hold - 1.0).max(0.0));
                    }
                }
                self.kick();
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                if let Some(p) = &self.path {
                    reveal_in_explorer(p);
                }
                self.begin_fade();
                Some(LRESULT(0))
            }
            WM_RBUTTONUP | WM_MBUTTONUP => {
                self.begin_fade();
                Some(LRESULT(0))
            }
            WM_SETCURSOR => {
                unsafe {
                    if let Ok(c) = LoadCursorW(None, if self.path.is_some() { IDC_HAND } else { IDC_ARROW }) {
                        SetCursor(Some(c));
                    }
                }
                Some(LRESULT(1))
            }
            WM_DPICHANGED | WM_CLOSE => Some(LRESULT(0)),
            _ => None,
        }
    }

    fn begin_fade(&mut self) {
        if self.fade_at.is_none() {
            self.fade_at = Some(Instant::now());
            self.kick();
        }
    }

    fn tick(&mut self, g: &Gfx) {
        if !self.visible {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_ANIM);
            }
            return;
        }
        // Smoothly chase the real progress.
        let target = self.progress;
        self.shown_progress += (target - self.shown_progress) * 0.35;
        if (target - self.shown_progress).abs() < 0.002 {
            self.shown_progress = target;
        }
        if let (Some(f), None, false) = (self.final_at, self.fade_at, self.hovering) {
            if secs(f) >= self.hold {
                self.fade_at = Some(Instant::now());
            }
        }
        if let Some(f) = self.fade_at {
            if secs(f) >= FADE_OUT {
                self.hide(g);
                return;
            }
        }
        self.render(g);
        let animating = self.kind == Kind::Working
            || self.kind == Kind::Waiting
            || secs(self.shown_at) < FADE_IN
            || self.final_at.is_some_and(|f| secs(f) < 0.4)
            || self.fade_at.is_some()
            || (self.final_at.is_some() && !self.hovering)
            || self.shown_progress != target;
        if !animating {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_ANIM);
            }
        }
    }

    fn render(&mut self, g: &Gfx) {
        let Some(mut sf) = self.surface.take() else { return };
        if sf.begin(g).is_ok() {
            self.draw(g);
            let _ = sf.end(g);
        }
        self.surface = Some(sf);
    }

    fn draw(&self, g: &Gfx) {
        g.clear(Color::hexa(0, 0.0));
        let s = self.scale;
        let fin = ease_out_cubic(secs(self.shown_at) / FADE_IN);
        let fout = self.fade_at.map(|f| 1.0 - ease_out_cubic(secs(f) / FADE_OUT)).unwrap_or(1.0);
        let opacity = fin * fout;
        let dy = (1.0 - fin) * 8.0 * s;
        g.push_opacity(opacity);
        g.set_transform(Matrix3x2::translation(0.0, dy.round()));

        let r = self.content;
        let rad = 13.0 * s;
        g.panel(r, rad, s);
        if self.hovering && self.path.is_some() {
            g.fill_rrect(r.inflate(-1.0), rad - 1.0, theme::HOVER.alpha(0.6));
        }

        // Status badge.
        let c = Pt::new(r.x0 + 29.0 * s, r.cy());
        let br = 14.0 * s;
        match self.kind {
            Kind::Working => {
                g.stroke_circle(c, br - 2.0 * s, 2.5 * s, Color::hexa(0xFFFFFF, 0.12));
                let t = secs(self.shown_at) * 5.5;
                if let Ok(arc) = spinner_arc(g, c, br - 2.0 * s, t) {
                    g.stroke_geom(&arc, 2.5 * s, theme::ACCENT_HOVER);
                }
            }
            Kind::Success | Kind::Waiting | Kind::Error => {
                let (col, icon) = match self.kind {
                    Kind::Success => (theme::SUCCESS, Icon::Check),
                    Kind::Waiting => (theme::WARN, Icon::Alert),
                    _ => (theme::ERROR, Icon::Alert),
                };
                // Pop-in on completion.
                let pop = self.final_at.map(|f| ease_back(secs(f) / 0.32)).unwrap_or(1.0);
                g.fill_circle(c, br * pop, col);
                g.icon(icon, c, 17.0 * s * pop, Color::hex(0xFFFFFF));
            }
        }

        // Text.
        let tx = r.x0 + 54.0 * s;
        let title_r = Rect::new(tx, r.y0 + 10.0 * s, r.x1 - 12.0 * s, r.y0 + 30.0 * s);
        g.text(&self.title, title_r, 13.5 * s, W_SEMIBOLD, theme::TEXT, Align::Left);
        let detail = if self.hovering && !self.hover_detail.is_empty() { &self.hover_detail } else { &self.detail };
        let detail_r = Rect::new(tx, r.y0 + 30.0 * s, r.x1 - 12.0 * s, r.y0 + 48.0 * s);
        g.text(detail, detail_r, 12.0 * s, W_REGULAR, theme::TEXT_DIM, Align::Left);

        // Progress bar along the bottom edge while working.
        if self.kind == Kind::Working || (self.final_at.is_some_and(|f| secs(f) < 0.35)) {
            let a = if self.kind == Kind::Working {
                1.0
            } else {
                1.0 - self.final_at.map(|f| secs(f) / 0.35).unwrap_or(1.0)
            };
            let track = Rect::new(r.x0 + 14.0 * s, r.y1 - 6.0 * s, r.x1 - 14.0 * s, r.y1 - 3.5 * s);
            g.fill_rrect(track, track.h() * 0.5, Color::hexa(0xFFFFFF, 0.08 * a));
            let pw = track.w() * self.shown_progress.clamp(0.0, 1.0);
            if pw > 1.0 {
                let bar = Rect::new(track.x0, track.y0, track.x0 + pw, track.y1);
                g.fill_rrect(bar, track.h() * 0.5, theme::ACCENT_HOVER.alpha(a));
            }
        }

        g.set_transform(Matrix3x2::identity());
        g.pop_layer();
    }
}

fn ease_back(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let c1 = 1.70158;
    let c3 = c1 + 1.0;
    1.0 + c3 * (t - 1.0).powi(3) + c1 * (t - 1.0).powi(2)
}

fn spinner_arc(g: &Gfx, c: Pt, r: f32, t: f32) -> Result<windows::Win32::Graphics::Direct2D::ID2D1Geometry> {
    use windows::Win32::Graphics::Direct2D::*;
    let a0 = t;
    let sweep = 1.6 + 0.9 * (t * 0.7).sin();
    let a1 = a0 + sweep;
    let p0 = Pt::new(c.x + r * a0.cos(), c.y + r * a0.sin());
    let p1 = Pt::new(c.x + r * a1.cos(), c.y + r * a1.sin());
    g.path(|sink| unsafe {
        sink.BeginFigure(p0.v(), D2D1_FIGURE_BEGIN_HOLLOW);
        sink.AddArc(&D2D1_ARC_SEGMENT {
            point: p1.v(),
            size: D2D_SIZE_F { width: r, height: r },
            rotationAngle: 0.0,
            sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
            arcSize: if sweep > std::f32::consts::PI { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL },
        });
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
    })
}

pub fn reveal_in_explorer(path: &std::path::Path) {
    let args = HSTRING::from(format!("/select,\"{}\"", path.display()));
    unsafe {
        ShellExecuteW(None, w!("open"), w!("explorer.exe"), &args, None, SW_SHOWNORMAL);
    }
}

#[cfg(feature = "devtools")]
impl Toast {
    /// Renders one toast state offscreen (for visual checks). Returns BGRA + size.
    pub fn dev_render(
        g: &Gfx,
        kind: Kind,
        title: &str,
        detail: &str,
        progress: f32,
        scale: f32,
    ) -> Result<(Vec<u8>, u32, u32)> {
        let s = scale;
        let title_w = g.measure(title, 13.5 * s, W_SEMIBOLD).0;
        let detail_w = g.measure(detail, 12.0 * s, W_REGULAR).0;
        let w = (54.0 * s + title_w.max(detail_w) + 20.0 * s).clamp(250.0 * s, 560.0 * s).round();
        let h = (58.0 * s).round();
        let margin = (22.0 * s).round();
        let old = Instant::now() - std::time::Duration::from_secs(5);
        let t = Toast {
            hwnd: HWND::default(),
            surface: None,
            visible: true,
            job: 0,
            kind,
            title: title.into(),
            detail: detail.into(),
            hover_detail: String::new(),
            path: None,
            progress,
            shown_progress: progress,
            shown_at: old,
            final_at: if kind == Kind::Working { None } else { Some(old) },
            hold: 100.0,
            fade_at: None,
            hovering: false,
            scale,
            anchor: Rect::default(),
            content: Rect::xywh(margin, margin, w, h),
        };
        let (ww, wh) = ((w + margin * 2.0) as u32, (h + margin * 2.0) as u32);
        let px = g.render_offscreen(ww, wh, || t.draw(g))?;
        Ok((px, ww, wh))
    }
}
